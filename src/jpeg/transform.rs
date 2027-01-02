//! Mirrors and rotates a file by moving its coefficients, which loses nothing (transupp.c, jctrans.c).

use crate::bit_writer::{BitBuffer, PendingBits};
use crate::block::{self, Block, NATURAL_ORDER, Zigzag};
use crate::decoder::{Decoder, Place, Scans};
use crate::encoder::write_icc_profile;
use crate::header::{ColorSpace, Frame, Grid, Process};
use crate::huffman::{STANDARD_AC, STANDARD_DC};
use crate::marker::*;
use crate::scan::MAX_BLOCKS_IN_MCU;
use crate::segment_writer::{AC_CLASS, write_huffman_table, write_scan_header, write_segment};
use crate::sequential_encoder::{STANDARD_CODES, write_block};
use crate::{Error, MAX_COMPONENTS, Result, wrapped, wrapped_mut};

/// The standard tables have no codes for more.
const MAX_DC_DIFFERENCE: u32 = 2047;
const MAX_AC: u16 = 1023;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transform {
    /// Left to right.
    MirrorHorizontally,
    /// Top to bottom.
    MirrorVertically,
    /// Rows become columns.
    Transpose,
    /// [`Self::Transpose`] and a half turn.
    Transverse,
    /// Clockwise.
    Rotate90,
    Rotate180,
    Rotate270,
}

pub struct Transformed {
    pub file: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// What a transform consists of, in this order.
#[derive(Clone, Copy)]
struct Steps {
    transpose: bool,
    mirror_x: bool,
    mirror_y: bool,
}

impl Steps {
    fn of(transform: Transform) -> Self {
        let (transpose, mirror_x, mirror_y) = match transform {
            Transform::MirrorHorizontally => (false, true, false),
            Transform::MirrorVertically => (false, false, true),
            Transform::Transpose => (true, false, false),
            Transform::Transverse => (true, true, true),
            Transform::Rotate90 => (true, true, false),
            Transform::Rotate180 => (false, true, true),
            Transform::Rotate270 => (true, false, true),
        };
        Self {
            transpose,
            mirror_x,
            mirror_y,
        }
    }

    /// Where the block at `x` and `y` of a component comes from, which is `grid` in size after the transform.
    fn source(self, grid: Grid, x: usize, y: usize) -> (usize, usize) {
        let x = if self.mirror_x { grid.wide - 1 - x } else { x };
        let y = if self.mirror_y { grid.high - 1 - y } else { y };
        if self.transpose { (y, x) } else { (x, y) }
    }
}

/// For each coefficient of a block, in zigzag order: which one it was, and 1 or -1 to multiply it with.
struct Moves([(u8, i16); 64]);

impl Moves {
    fn new(steps: Steps) -> Self {
        let mut zigzag = [0; 64];
        for (k, natural) in (0..).zip(NATURAL_ORDER) {
            *wrapped_mut(&mut zigzag, natural.into()) = k;
        }
        Self(NATURAL_ORDER.map(|natural| {
            let (row, column) = (natural / 8, natural % 8);
            let from = if steps.transpose {
                8 * column + row
            } else {
                natural
            };
            // Mirroring negates the cosines of odd frequencies.
            let is_odd = steps.mirror_x && column % 2 == 1;
            let is_negative = is_odd != (steps.mirror_y && row % 2 == 1);
            let sign = if is_negative { -1 } else { 1 };
            (*wrapped(&zigzag, from.into()), sign)
        }))
    }

    /// Also returns a bit for each coefficient that is not zero. None if there is no code for an AC coefficient.
    fn apply(&self, from: &Block) -> Option<(Block, u64)> {
        let (mut to, mut nonzero, mut largest) = (block::ZERO, 0, 0);
        for (k, &(source, sign)) in self.0.iter().enumerate() {
            let value = from.at(source.into()).wrapping_mul(sign);
            *to.at_mut(k) = value;
            nonzero |= u64::from(value != 0) << k;
            if k != 0 {
                largest = value.unsigned_abs().max(largest);
            }
        }
        (largest <= MAX_AC).then_some((to, nonzero))
    }

    fn apply_to_quant_table(&self, from: &Block) -> Block {
        let mut to = block::ZERO;
        for (k, &(source, _)) in self.0.iter().enumerate() {
            *to.at_mut(k) = from.at(source.into());
        }
        to
    }
}

/// The steps of a table in zigzag order, and if any of them takes two bytes.
fn write_quant_table(out: &mut Vec<u8>, number: u8, table: &Block) -> Result<bool> {
    let steps: [[u8; 2]; 64] = core::array::from_fn(|k| table.at(k).to_be_bytes());
    let is_wide = steps.iter().any(|&[high, _]| high != 0);
    if is_wide {
        write_segment(out, DQT, &[&[0x10 | number], steps.as_flattened()])?;
    } else {
        write_segment(out, DQT, &[&[number], &steps.map(|[_, low]| low)])?;
    }
    Ok(is_wide)
}

impl Decoder<'_> {
    /// Only whole MCUs can move to the left or to the top, so there is no result if `transform` takes a part of one there. Neither
    /// is there for a file that cannot be written as a baseline one with the same coefficients, or that is smoothed when decoded.
    /// Of the metadata, the ICC profile and the density are kept.
    pub fn transform(mut self, transform: Transform) -> Result<Option<Transformed>> {
        let steps = Steps::of(transform);
        if self.frame.precision != 8 || self.frame.process == Process::Lossless {
            return Ok(None);
        }
        self.frame.ignore_lone_sampling();
        let frame = if steps.transpose {
            self.frame.transposed()
        } else {
            self.frame
        };
        let (mcu_width, mcu_height) = (8 * frame.max_h(), 8 * frame.max_v());
        let blocks_in_mcu = frame.components().iter().map(|it| it.h * it.v);
        if steps.mirror_x && !usize::from(frame.width).is_multiple_of(mcu_width)
            || steps.mirror_y && !usize::from(frame.height).is_multiple_of(mcu_height)
            || blocks_in_mcu.sum::<usize>() > MAX_BLOCKS_IN_MCU
        {
            return Ok(None);
        }

        let color_space = self.segments.color_space(&self.frame);
        let icc_profile = self.segments.icc_profile()?;
        let is_only_scan = self.is_only_scan();
        let scans = self.read_scans(is_only_scan)?;
        if scans.accuracy.is_some() {
            return Ok(None);
        }

        let moves = Moves::new(steps);
        let mut out = Vec::new();
        out.extend_from_slice(&[0xFF, SOI]);
        match (color_space, self.segments.adobe_transform) {
            (ColorSpace::Gray | ColorSpace::Ycc, _) => {
                let [unit, x0, x1, y0, y1] = self.segments.density;
                let density = if steps.transpose {
                    [unit, y0, y1, x0, x1]
                } else {
                    [unit, x0, x1, y0, y1]
                };
                write_segment(&mut out, APP0, &[&JFIF, &[1, 1], &density, &[0, 0]])?;
            }
            (_, Some(transform)) => {
                write_segment(&mut out, APP14, &[&ADOBE, &[0, 100, 0, 0, 0, 0, transform]])?;
            }
            _ => {}
        }
        write_icc_profile(&mut out, icc_profile.as_deref())?;

        let mut written: [Option<&Block>; 4] = [None; 4];
        let mut is_baseline = true;
        for (index, component) in frame.components().iter().enumerate() {
            let table = wrapped(&scans.quant.tables, index);
            if !wrapped(&scans.quant.is_set, index) {
                return Ok(None);
            }
            match wrapped_mut(&mut written, component.quant_table.into()) {
                // The number was given to another table between two scans.
                Some(earlier) if earlier.0 != table.0 => return Ok(None),
                Some(_) => {}
                none => {
                    let moved = moves.apply_to_quant_table(table);
                    is_baseline &= !write_quant_table(&mut out, component.quant_table, &moved)?;
                    *none = Some(table);
                }
            }
        }

        let size = [frame.height, frame.width].map(u16::to_be_bytes);
        let count = frame.components().len();
        let mut components = [[0; 3]; MAX_COMPONENTS];
        let mut scan_components = [[0; 2]; MAX_COMPONENTS];
        // As jpeg_set_colorspace() gives them out.
        let codes: [usize; MAX_COMPONENTS] = match color_space {
            ColorSpace::Ycc | ColorSpace::Ycck => [0, 1, 1, 0],
            ColorSpace::Gray | ColorSpace::Rgb | ColorSpace::Cmyk => [0; 4],
        };
        for (index, it) in frame.components().iter().enumerate() {
            let sampling = (it.h << 4 | it.v) as u8;
            *wrapped_mut(&mut components, index) = [it.id, sampling, it.quant_table];
            let tables = 0x11 * *wrapped(&codes, index) as u8;
            *wrapped_mut(&mut scan_components, index) = [it.id, tables];
        }
        let components = components.get(..count).unwrap_or_default();
        write_segment(
            &mut out,
            if is_baseline { SOF0 } else { SOF1 },
            &[
                &[8],
                size.as_flattened(),
                &[count as u8],
                components.as_flattened(),
            ],
        )?;
        let tables = (0..).zip(&STANDARD_DC).zip(&STANDARD_AC);
        for ((number, dc), ac) in tables.take(1 + usize::from(codes.contains(&1))) {
            write_huffman_table(&mut out, number, dc)?;
            write_huffman_table(&mut out, AC_CLASS + number, ac)?;
        }
        let scan_components = scan_components.get(..count).unwrap_or_default();
        write_scan_header(&mut out, scan_components, [0, 63, 0])?;

        if !write_moved_blocks(&mut out, &frame, &scans, steps, &moves, &codes)? {
            return Ok(None);
        }
        out.try_reserve(2)?;
        out.extend_from_slice(&[0xFF, EOI]);
        let _ = out.try_shrink_to_fit();
        Ok(Some(Transformed {
            file: out,
            width: frame.width.into(),
            height: frame.height.into(),
        }))
    }
}

/// `frame` is the one to write. Returns false at a coefficient that there is no code for.
#[inline(never)]
fn write_moved_blocks(
    out: &mut Vec<u8>,
    frame: &Frame,
    scans: &Scans,
    steps: Steps,
    moves: &Moves,
    codes: &[usize; MAX_COMPONENTS],
) -> Result<bool> {
    let mcus = frame.size_in_mcus();
    let mut predictions = [0; MAX_COMPONENTS];
    let (mut buffer, mut bits) = (BitBuffer::new(out), PendingBits::NONE);
    for mcu_row in 0..mcus.high {
        for mcu in 0..mcus.wide {
            for (index, component) in frame.components().iter().enumerate() {
                let grid = frame.size_in_blocks(*component);
                let codes = wrapped(&STANDARD_CODES, *wrapped(codes, index));
                let prediction = wrapped_mut(&mut predictions, index);
                for y in mcu_row * component.v..(mcu_row + 1) * component.v {
                    for x in mcu * component.h..(mcu + 1) * component.h {
                        let (moved, nonzero) = if x < grid.wide && y < grid.high {
                            let (x, y) = steps.source(grid, x, y);
                            let from = scans.coefficients.blocks_from(Place {
                                component: index,
                                x,
                                y,
                            });
                            match moves.apply(from.first().ok_or(Error::Internal)?) {
                                Some(moved) => moved,
                                None => return Ok(false),
                            }
                        } else {
                            // Only fills the MCU, with what takes the fewest bits.
                            let mut filler = block::ZERO;
                            *filler.dc_mut() = *prediction;
                            (filler, 0)
                        };
                        let difference = i32::from(moved.dc()) - i32::from(*prediction);
                        if difference.unsigned_abs() > MAX_DC_DIFFERENCE {
                            return Ok(false);
                        }
                        write_block(
                            (&moved, &[nonzero]),
                            prediction,
                            codes,
                            &mut bits,
                            &mut buffer,
                        )?;
                    }
                }
            }
        }
    }
    bits.finish(&mut buffer)?;
    Ok(true)
}

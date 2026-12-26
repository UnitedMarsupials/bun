import { expect, test } from "bun:test";
import { bunEnv, bunExe, isWindows, tempDir } from "harness";
import { linkSync, realpathSync, statSync, symlinkSync } from "node:fs";
import { join } from "node:path";

// `bun install` makes hard links, so a file of one package is often also a file of another.
const names = ["a", "b", "c"];

function linkedDirs() {
  const dir = tempDir("run-hard-link", {
    "a/script.js": `
      console.log(JSON.stringify([
        require("./name.js"), require("node:path").basename(__dirname), Bun.main === __filename, require.main === module,
      ]));`,
    ...Object.fromEntries(names.map(name => [`${name}/name.js`, `module.exports = "${name}";`])),
  });
  for (const name of names.slice(1)) linkSync(join(dir + "", "a/script.js"), join(dir + "", name, "script.js"));
  return dir;
}

test.concurrent.each(["file", "symlink"])(
  "a script with several hard links runs as the %s that was named",
  async kind => {
    if (kind === "symlink" && isWindows) return;
    using dir = linkedDirs();
    const file = kind === "file" ? "script.js" : "link.js";
    if (kind === "symlink") for (const name of names) symlinkSync("script.js", join(dir + "", name, file));

    for (const name of [...names, ...names.toReversed()]) {
      await using proc = Bun.spawn({
        cmd: [bunExe(), `${name}/${file}`],
        env: bunEnv,
        cwd: dir + "",
        stdout: "pipe",
        stderr: "pipe",
      });
      const [stdout, stderr, exitCode] = await Promise.all([proc.stdout.text(), proc.stderr.text(), proc.exited]);
      expect({ stdout: stdout.trim(), stderr, exitCode }).toEqual({
        stdout: JSON.stringify([name, name, true, true]),
        stderr: "",
        exitCode: 0,
      });
    }
  },
);

test("realpath keeps the name of a file with several hard links", () => {
  using dir = linkedDirs();
  const root = realpathSync.native(dir + "");
  for (const name of [...names, ...names.toReversed()]) {
    const path = join(root, name, "script.js");
    expect(realpathSync(path)).toBe(path);
    expect(realpathSync.native(path)).toBe(path);
  }
});

test.skipIf(isWindows)("a symlink to a file with several hard links resolves to the one it names", () => {
  using dir = linkedDirs();
  const root = realpathSync.native(dir + "");
  for (const name of names) symlinkSync(`${name}/script.js`, join(root, `${name}.js`));
  // The kernel has seen every name, and `c/script.js` last.
  for (const name of names) statSync(join(root, name, "script.js"));
  for (const name of names) {
    expect(require.resolve(join(root, `${name}.js`))).toBe(join(root, name, "script.js"));
  }
});

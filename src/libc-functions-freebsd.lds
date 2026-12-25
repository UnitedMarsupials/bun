/*
 * As in libc-functions.lds, for FreeBSD: its libc has no bsd_signal, sysv_signal and __sysv_signal.
 */
{
    global:
	sigaction;
	signal;
	sigset;
	sigignore;
	pthread_sigmask;
	sigprocmask;
	sighold;
	sigblock;
	sigsetmask;
};

//! Terminal key handling for interrupting a running turn.
//!
//! The REPL reads input in canonical mode, so a line is delivered only after
//! Enter. To see Esc while a turn runs, [`TerminalMode`] temporarily disables
//! canonical input, echo, and signal generation; [`TurnKeyReader`] then reads
//! raw bytes on a helper thread and reports only the two keys the turn cares
//! about.
//!
//! An approval prompt asks a different question on the same stdin, so both
//! readers share one [`StdinGate`]: the prompt restores canonical mode and
//! owns stdin until it is answered, and the key reader waits instead of
//! consuming the answer.
//!
//! The platform must support termios; on other targets [`TerminalMode::enable`]
//! returns `None` and the caller falls back to signal-based Ctrl-C handling.

#[cfg(unix)]
pub(crate) use imp::{Interrupt, StdinGate, TerminalMode, TurnKey, TurnKeyReader};

#[cfg(unix)]
mod imp {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::termios::{LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr};
    use tokio::sync::mpsc;

    /// How long the reader blocks before re-checking its stop flag.
    const POLL_INTERVAL: Timespec = Timespec {
        tv_sec: 0,
        tv_nsec: 50_000_000,
    };

    /// How long to wait for the bytes that follow a lone Esc byte.
    const ESCAPE_GRACE: Timespec = Timespec {
        tv_sec: 0,
        tv_nsec: 25_000_000,
    };

    /// How long the key reader waits before retrying the stdin gate.
    const GATE_RETRY: Duration = Duration::from_millis(2);

    const ESC: u8 = 0x1b;
    const CTRL_C: u8 = 0x03;

    /// What a key pressed during a turn asks the run to do.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum TurnKey {
        /// Esc: interrupt the current turn.
        Cancel,
        /// The first Ctrl-C: remember it and show a hint.
        ArmExit,
        /// The second Ctrl-C: leave the program.
        Exit,
    }

    /// Tracks whether the next Ctrl-C should exit.
    #[derive(Debug, Default, Clone, Copy)]
    pub(crate) struct ExitPrompt {
        armed: bool,
    }

    impl ExitPrompt {
        /// Records a Ctrl-C and returns the key it stands for.
        pub(crate) fn ctrl_c(&mut self) -> TurnKey {
            if std::mem::replace(&mut self.armed, true) {
                TurnKey::Exit
            } else {
                TurnKey::ArmExit
            }
        }

        /// Records Esc, which clears a pending exit.
        pub(crate) fn cancel(&mut self) -> TurnKey {
            self.armed = false;
            TurnKey::Cancel
        }
    }

    /// Watches for Ctrl-C between prompts.
    ///
    /// The receiver lives for the whole REPL rather than being created per
    /// prompt: a signal that lands between two prompts is buffered here
    /// instead of being dropped, which second-press-to-exit depends on.
    #[derive(Debug)]
    pub(crate) struct Interrupt(tokio::signal::unix::Signal);

    impl Interrupt {
        /// Starts listening for Ctrl-C.
        pub(crate) fn listen() -> io::Result<Self> {
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).map(Self)
        }

        /// Waits for the next Ctrl-C.
        pub(crate) async fn next(&mut self) {
            let _ = self.0.recv().await;
        }
    }

    /// Arbitrates stdin between the key reader and approval prompts.
    ///
    /// Whoever holds the lock owns stdin: the key reader for one poll cycle,
    /// an approval prompt until it is answered. Without this, the key reader
    /// would consume the bytes the user types at the prompt.
    #[derive(Debug, Default)]
    pub(crate) struct StdinGate {
        /// Whether [`TerminalMode`] has stdin in character-at-a-time mode.
        active: AtomicBool,
        owner: Mutex<()>,
    }

    impl StdinGate {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        fn lock(&self) -> MutexGuard<'_, ()> {
            self.owner.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn try_lock(&self) -> Option<MutexGuard<'_, ()>> {
            match self.owner.try_lock() {
                Ok(guard) => Some(guard),
                Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            }
        }

        /// Runs a blocking line prompt with line editing restored.
        ///
        /// While the turn's key reader runs, stdin is in character mode with
        /// echo off. A prompt cannot be answered like that, so the terminal
        /// temporarily gets canonical mode and echo back, and the key reader
        /// waits on the gate until the answer is read.
        pub(crate) fn prompt<T>(&self, prompt: impl FnOnce() -> T) -> T {
            let _owner = self.lock();
            if !self.active.load(Ordering::Relaxed) {
                return prompt();
            }
            let stdin = io::stdin();
            let Ok(raw) = tcgetattr(&stdin) else {
                return prompt();
            };
            let mut cooked = raw.clone();
            cooked
                .local_modes
                .insert(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG);
            if tcsetattr(&stdin, OptionalActions::Now, &cooked).is_err() {
                return prompt();
            }
            let _restore = RestoreTermios(raw);
            prompt()
        }
    }

    /// Puts the character-at-a-time settings back when a prompt finishes.
    struct RestoreTermios(rustix::termios::Termios);

    impl Drop for RestoreTermios {
        fn drop(&mut self) {
            let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
        }
    }

    /// Termios settings that deliver keys without waiting for Enter.
    ///
    /// Canonical mode, echo, and `ISIG` are disabled; output processing stays
    /// untouched, so newlines printed by the observer still render correctly.
    #[derive(Debug)]
    pub(crate) struct TerminalMode {
        original: rustix::termios::Termios,
        gate: Arc<StdinGate>,
    }

    impl TerminalMode {
        /// Switches stdin to character-at-a-time input.
        ///
        /// # Errors
        ///
        /// Returns the terminal error when stdin is not a terminal or the
        /// settings cannot be applied.
        pub(crate) fn enable(gate: &Arc<StdinGate>) -> io::Result<Option<Self>> {
            let stdin = io::stdin();
            let original = tcgetattr(&stdin)?;
            let mut mode = original.clone();
            mode.local_modes
                .remove(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG);
            mode.special_codes[SpecialCodeIndex::VTIME] = 0;
            mode.special_codes[SpecialCodeIndex::VMIN] = 1;
            tcsetattr(&stdin, OptionalActions::Now, &mode)?;
            gate.active.store(true, Ordering::Relaxed);
            Ok(Some(Self {
                original,
                gate: Arc::clone(gate),
            }))
        }
    }

    impl Drop for TerminalMode {
        fn drop(&mut self) {
            // Wait for a prompt that was already reading, so the terminal is
            // left in the state the shell expects.
            let _owner = self.gate.lock();
            self.gate.active.store(false, Ordering::Relaxed);
            let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.original);
        }
    }

    /// Reads Esc and Ctrl-C while a turn runs.
    ///
    /// Dropping the reader stops the helper thread and waits for it, so no
    /// stray reader is left behind on stdin before the next prompt.
    #[derive(Debug)]
    pub(crate) struct TurnKeyReader {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        keys: mpsc::UnboundedReceiver<TurnKey>,
    }

    impl TurnKeyReader {
        /// Starts reading keys from stdin.
        #[expect(
            clippy::unnecessary_wraps,
            reason = "targets without termios cannot read keys, so the API returns Option"
        )]
        pub(crate) fn start(gate: &Arc<StdinGate>) -> Option<Self> {
            let (sender, keys) = mpsc::unbounded_channel();
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let thread_gate = Arc::clone(gate);
            let handle = std::thread::spawn(move || read_keys(&thread_stop, &thread_gate, &sender));
            Some(Self {
                stop,
                handle: Some(handle),
                keys,
            })
        }

        /// Waits for the next key.
        ///
        /// Once the reader thread has stopped this future never completes, so
        /// it can stay in a `select!` without spinning.
        pub(crate) async fn next(&mut self) -> TurnKey {
            match self.keys.recv().await {
                Some(key) => key,
                None => std::future::pending().await,
            }
        }
    }

    impl Drop for TurnKeyReader {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn read_keys(stop: &AtomicBool, gate: &StdinGate, sender: &mpsc::UnboundedSender<TurnKey>) {
        let mut exit = ExitPrompt::default();
        while let Some(_owner) = lock_when_free(stop, gate) {
            match readable(POLL_INTERVAL) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => break,
            }
            let stdin = io::stdin();
            let mut stdin = stdin.lock();
            let Some(byte) = read_byte(&mut stdin) else {
                break;
            };
            let key = match byte {
                ESC => {
                    match readable(ESCAPE_GRACE) {
                        // Bytes after Esc mean an escape sequence (an arrow
                        // key, Alt+key, ...), not an interrupt.
                        Ok(true) => {
                            let _ = drain_sequence(&mut stdin, stop);
                            continue;
                        }
                        _ => exit.cancel(),
                    }
                }
                CTRL_C => exit.ctrl_c(),
                // Typed text has no meaning mid-turn; it is consumed here and
                // not echoed.
                _ => continue,
            };
            if sender.send(key).is_err() {
                break;
            }
        }
    }

    /// Takes the stdin gate, waiting for any approval prompt to finish.
    ///
    /// Returns `None` once the reader has been asked to stop, so a prompt
    /// waiting for input cannot keep a finished turn alive.
    fn lock_when_free<'a>(stop: &AtomicBool, gate: &'a StdinGate) -> Option<MutexGuard<'a, ()>> {
        loop {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(owner) = gate.try_lock() {
                return Some(owner);
            }
            std::thread::sleep(GATE_RETRY);
        }
    }

    /// Whether stdin has a byte ready within `timeout`.
    fn readable(timeout: Timespec) -> io::Result<bool> {
        let stdin = io::stdin();
        let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
        let ready = poll(&mut fds, Some(&timeout))?;
        Ok(ready > 0 && fds[0].revents().contains(PollFlags::IN))
    }

    /// Consumes the rest of an escape sequence so its bytes are not read as
    /// keys.
    fn drain_sequence(stdin: &mut impl io::Read, stop: &AtomicBool) -> io::Result<()> {
        let Some(first) = read_byte(stdin) else {
            return Ok(());
        };
        if !matches!(first, b'[' | b'O') {
            // Alt+key: one byte after Esc.
            return Ok(());
        }
        while !stop.load(Ordering::Relaxed) && readable(ESCAPE_GRACE)? {
            let Some(byte) = read_byte(stdin) else {
                return Ok(());
            };
            if (0x40..=0x7e).contains(&byte) {
                break;
            }
        }
        Ok(())
    }

    fn read_byte(stdin: &mut impl io::Read) -> Option<u8> {
        let mut byte = [0_u8; 1];
        loop {
            match stdin.read(&mut byte) {
                Ok(1) => return Some(byte[0]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                _ => return None,
            }
        }
    }
}

#[cfg(not(unix))]
pub(crate) use fallback::{Interrupt, StdinGate, TerminalMode, TurnKey, TurnKeyReader};

#[cfg(not(unix))]
mod fallback {
    use std::convert::Infallible;

    /// Key presses are unavailable without termios.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum TurnKey {
        Cancel,
        ArmExit,
        Exit,
    }

    /// Mirrors the Unix exit prompt for non-Unix builds.
    #[allow(dead_code, reason = "kept in sync with the Unix implementation")]
    #[derive(Debug, Default, Clone, Copy)]
    pub(crate) struct ExitPrompt {
        armed: bool,
    }

    impl ExitPrompt {
        pub(crate) fn ctrl_c(&mut self) -> TurnKey {
            if std::mem::replace(&mut self.armed, true) {
                TurnKey::Exit
            } else {
                TurnKey::ArmExit
            }
        }

        pub(crate) fn cancel(&mut self) -> TurnKey {
            self.armed = false;
            TurnKey::Cancel
        }
    }

    /// Watches for Ctrl-C between prompts.
    ///
    /// Without a persistent Unix signal receiver, each wait registers a fresh
    /// one; the platform has no equivalent of `Signal::recv`.
    #[derive(Debug)]
    pub(crate) struct Interrupt;

    impl Interrupt {
        pub(crate) fn listen() -> std::io::Result<Self> {
            Ok(Self)
        }

        pub(crate) async fn next(&mut self) {
            let _ = tokio::signal::ctrl_c().await;
        }
    }

    /// Nothing here reads stdin in the background, so prompts need no gate.
    #[derive(Debug)]
    pub(crate) struct StdinGate;

    impl StdinGate {
        pub(crate) fn new() -> Self {
            Self
        }

        pub(crate) fn prompt<T>(&self, prompt: impl FnOnce() -> T) -> T {
            prompt()
        }
    }

    /// Raw terminal mode needs termios, so it is never enabled here.
    #[derive(Debug)]
    pub(crate) struct TerminalMode(Infallible);

    impl TerminalMode {
        pub(crate) fn enable(_gate: &std::sync::Arc<StdinGate>) -> std::io::Result<Option<Self>> {
            Ok(None)
        }
    }

    /// A reader that never yields a key.
    #[derive(Debug)]
    pub(crate) struct TurnKeyReader(Infallible);

    impl TurnKeyReader {
        pub(crate) fn start(_gate: &std::sync::Arc<StdinGate>) -> Option<Self> {
            None
        }

        pub(crate) async fn next(&mut self) -> TurnKey {
            std::future::pending().await
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::imp::{ExitPrompt, TurnKey};

    #[test]
    fn a_second_ctrl_c_exits() {
        let mut exit = ExitPrompt::default();
        assert_eq!(exit.ctrl_c(), TurnKey::ArmExit);
        assert_eq!(exit.ctrl_c(), TurnKey::Exit);
    }

    #[test]
    fn escape_clears_the_exit_arm() {
        let mut exit = ExitPrompt::default();
        assert_eq!(exit.ctrl_c(), TurnKey::ArmExit);
        assert_eq!(exit.cancel(), TurnKey::Cancel);
        assert_eq!(exit.ctrl_c(), TurnKey::ArmExit);
    }
}

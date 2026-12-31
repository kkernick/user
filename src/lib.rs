#![doc = include_str!("../README.md")]

use nix::{
    errno::Errno,
    unistd::{ResGid, ResUid, getresgid, getresuid, setresgid, setresuid},
};
use parking_lot::{Condvar, Mutex, RwLock};
use std::{cell::RefCell, error, fmt, mem, sync::LazyLock};

/// The Real, Effective, and Saved UID of the application.
static USER: RwLock<LazyLock<ResUid>> =
    RwLock::new(LazyLock::new(|| getresuid().expect("Failed to get UID!")));

/// Get the current user IDs
pub fn user() -> ResUid {
    **USER.read()
}

/// The Real, Effective, and Saved GID of the application.
static GROUP: RwLock<LazyLock<ResGid>> =
    RwLock::new(LazyLock::new(|| getresgid().expect("Failed to get GID!")));

/// Get the current group IDs
pub fn group() -> ResGid {
    **GROUP.read()
}

/// Whether the system is actually running under setuid. If false, all functions here
/// are no-ops.
static SETUID: RwLock<LazyLock<bool>> = RwLock::new(LazyLock::new(|| {
    let user = user();
    let group = group();
    user.effective != user.real || group.real != group.effective
}));

pub fn setuid() -> bool {
    **SETUID.read()
}

/// The global cooperative state.
///
/// Access to this state is synchronized with `WAKELOCK`. The mutex is held
/// while changing the process mode so that no cooperating caller can observe
/// an intermediate transition.
struct State {
    /// The current mode in the schedule.
    mode: Mode,

    /// How many scopes are using this schedule.
    cooperating: usize,

    /// The mode the process operated under before the current schedule
    /// began. This is restored when the last scope is dropped, regardless
    /// of which thread drops it.
    original: Mode,
}

/// The current cooperative state.
///
/// A single process-wide mode may have multiple cooperating scopes, including
/// scopes belonging to different threads.
static STATE: Mutex<State> = Mutex::new(State {
    mode: Mode::Original,
    cooperating: 0,
    original: Mode::Original,
});

/// A condition variable for threads waiting for the cooperative state to
/// become available for their requested mode.
static WAKELOCK: Condvar = Condvar::new();

thread_local! {
    /// The modes held by `UserLock`s in this thread, from outermost to
    /// innermost.
    ///
    /// This is a stack rather than a counter because a thread may own
    /// multiple nested scopes with different modes:
    ///
    /// When a thread owns the entire cooperative state, changing mode pushes
    /// the new mode onto this stack. Dropping that scope restores the mode
    /// immediately below it.
    static HELD: RefCell<Vec<Mode>> = const { RefCell::new(Vec::new()) };
}

pub struct UserScope;
impl UserScope {
    /// Acquire a new lock for the Operating Mode.
    ///
    /// This object is scoped such that you can guarantee that the `SetUID`
    /// operating mode will be set to `mode` so long as this object is in scope.
    ///
    /// Threads that need the same mode can cooperate, and a single thread can
    /// have multiple different modes nested within one another.
    ///
    /// ## Errors
    ///
    /// If the mode cannot be switched using the underlying
    /// `setresuid`/`setresgid` calls.
    ///
    /// ## Panics
    ///
    /// If the underlying syscall fails
    #[allow(clippy::significant_drop_tightening, clippy::arithmetic_side_effects)]
    pub fn new(mode: Mode) -> Self {
        loop {
            let mut state = STATE.lock();

            let held = HELD.with_borrow(Vec::len);

            // If the state is empty or we own it, change the mode.
            if state.cooperating == 0 || state.cooperating == held {
                // Capture the pre-schedule mode when the first scope is
                // acquired, so the final drop can always restore it.
                if state.cooperating == 0 {
                    state.original = state.mode;
                }
                let previous = state.mode;
                crate::switch(mode).expect("FATAL: Could not change operating mode");

                HELD.with_borrow_mut(|held| held.push(previous));
                state.mode = mode;
                state.cooperating += 1;

                mem::drop(state);
                WAKELOCK.notify_all();
                return Self {};

            // If we can cooperate, increment the cooperative count.
            } else if state.mode == mode {
                // With cooperation, we push the existing state to prevent
                // a restore in drop.
                HELD.with_borrow_mut(|held| held.push(state.mode));

                state.cooperating += 1;
                return Self {};
            }

            // Wait for the schedule to change.
            WAKELOCK.wait(&mut state);
        }
    }
}

impl Drop for UserScope {
    #[allow(
        clippy::significant_drop_tightening,
        clippy::arithmetic_side_effects,
        clippy::unwrap_used
    )]
    fn drop(&mut self) {
        let mut state = STATE.lock();

        let previous = HELD.with_borrow_mut(|held| held.pop().unwrap());

        // Remove our scope
        state.cooperating -= 1;
        let empty = state.cooperating == 0;

        // If the schedule is empty, or this thread owns all remaining scopes,
        // revert the mode.
        if empty || state.cooperating == HELD.with_borrow(Vec::len) {
            let restore = if empty { state.original } else { previous };
            if state.mode != restore {
                crate::switch(restore).expect("FAILED: Could not restore operating mode");
                state.mode = restore;
            }
        }

        mem::drop(state);
        WAKELOCK.notify_all();
    }
}

/// An error when trying to change UID/GID.
#[derive(Debug)]
pub struct Error {
    /// The UID we were trying to change to
    mode: Mode,

    /// The error we got from the syscall.
    errno: Errno,

    /// What syscall we tried to use
    call: &'static str,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{}: Failed to change UID to {}: {}",
            self.call, self.mode, self.errno
        )
    }
}
impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        Some(&self.errno as &dyn error::Error)
    }
}
impl From<Error> for Errno {
    fn from(val: Error) -> Self {
        val.errno
    }
}
impl Error {
    #[must_use]
    pub const fn new(mode: Mode, errno: Errno, call: &'static str) -> Self {
        Self { mode, errno, call }
    }
}

/// A `SetUID` mode.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Transition to the Real user, setting both Real and Effective
    /// to `USER.real`, while saving Effective to Saved.
    Real,

    /// Transition to the Effective user, setting both Real and Effective
    /// to `USER.effective`, while saving Real to Saved.
    Effective,

    /// The current operating mode. This is functionally a no-op except for
    /// in drop, where it drops whatever the current mode happens to be.
    Existing,

    /// Revert to the program's original operating mode. For set, this
    /// mode is functionally identical to using `revert()`. For drop, it
    /// acts as `user::revert()`.
    Original,
}
impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let user = user();
        match self {
            Self::Real => write!(f, "{}", user.real),
            Self::Effective => write!(f, "{}", user.effective),
            Self::Existing => write!(f, "Existing"),
            Self::Original => write!(f, "{}/{}/{}", user.real, user.effective, user.saved),
        }
    }
}

/// Set the current operating mode.
///
/// Note this is *not* thread safe. If you use this while any `UserScope`s are active,
/// you will break it.
///
/// ## Errors
///
/// If the underlying syscall fails.
///
/// ## Panics
///
/// If a `UserScope` is active in any thread
#[allow(clippy::significant_drop_tightening)]
pub fn set(mode: Mode) -> Result<(), Error> {
    if !setuid() {
        return Ok(());
    }

    let mut lock = STATE.lock();
    assert_eq!(
        lock.cooperating, 0,
        "State cannot be set while a Scope is active"
    );
    lock.mode = mode;
    switch(mode)
}

/// Internal function to switch states.
fn switch(mode: Mode) -> Result<(), Error> {
    if !setuid() {
        return Ok(());
    }

    let user = user();
    let group = group();
    match mode {
        Mode::Real => {
            setresuid(user.real, user.real, user.effective)
                .map_err(|e| Error::new(mode, e, "setresuid"))?;
            setresgid(group.real, group.real, group.effective)
                .map_err(|e| Error::new(mode, e, "setresgid"))?;
        }
        Mode::Effective => {
            setresuid(user.effective, user.effective, user.real)
                .map_err(|e| Error::new(mode, e, "setresuid"))?;
            setresgid(group.effective, group.effective, group.real)
                .map_err(|e| Error::new(mode, e, "setresgid"))?;
        }
        Mode::Original => {
            setresuid(user.real, user.effective, user.saved)
                .map_err(|e| Error::new(Mode::Original, e, "setresuid"))?;
            setresgid(group.real, group.effective, group.saved)
                .map_err(|e| Error::new(Mode::Original, e, "setresgid"))?;
        }
        Mode::Existing => {}
    }

    Ok(())
}
/// Destructively change mode, preventing the process from returning.
/// This function will set Real, Effective, and Saved values to the
/// desired Mode. This prevents the process from changing their mode
///
/// ## Errors
/// If the underlying syscall fails
///
/// ## Safety
///
/// This function *can* change the global setuid bookkeeping. It cannot be used with
/// multiple threads, as doing so can corrupt the global state and lead to undefined
/// behavior.
pub unsafe fn drop(mode: Mode) -> Result<(), Error> {
    if !setuid() {
        return Ok(());
    }

    let user = user();
    let group = group();

    match mode {
        Mode::Real => {
            setresuid(user.real, user.real, user.real)
                .map_err(|e| Error::new(mode, e, "setresuid"))?;
            setresgid(group.real, group.real, group.real)
                .map_err(|e| Error::new(mode, e, "setresgid"))?;
        }
        Mode::Effective => {
            setresuid(user.effective, user.effective, user.effective)
                .map_err(|e| Error::new(mode, e, "setresuid"))?;
            setresgid(group.effective, group.effective, group.effective)
                .map_err(|e| Error::new(mode, e, "setresgid"))?;
        }
        Mode::Original => {
            setresuid(user.real, user.effective, user.saved)
                .map_err(|e| Error::new(Mode::Original, e, "setresuid"))?;
            setresgid(group.real, group.effective, group.saved)
                .map_err(|e| Error::new(Mode::Original, e, "setresgid"))?;
        }
        Mode::Existing => {
            let (user, group) = (
                getresuid().map_err(|e| Error::new(mode, e, "getresuid"))?,
                getresgid().map_err(|e| Error::new(mode, e, "getresgid"))?,
            );
            setresuid(user.real, user.real, user.real)
                .map_err(|e| Error::new(mode, e, "setresuid"))?;
            setresgid(group.real, group.real, group.real)
                .map_err(|e| Error::new(mode, e, "setresgid"))?;
        }
    }

    // Update bookkeeping
    let uid = getresuid().map_err(|e| Error::new(Mode::Existing, e, "getresuid"))?;
    let gid = getresgid().map_err(|e| Error::new(Mode::Existing, e, "getresgid"))?;
    let setuid = (uid.real != uid.effective) || (gid.real != gid.effective);

    **USER.write() = uid;
    **GROUP.write() = gid;
    **SETUID.write() = setuid;

    Ok(())
}

/// Get the current user mode
///
/// Note that this is not thread-safe, and your program can suffer
/// from TOC-TOU problems if you assume this value will remain the same
/// when you actually need to perform a privileged operation in a multi-threaded
/// environment.
///
/// ## Errors
/// If the underlying syscall fails
pub fn current() -> Result<Mode, Error> {
    let uid = getresuid()
        .map_err(|e| Error::new(Mode::Existing, e, "getresuid"))?
        .real;

    let user = user();
    if uid == user.real {
        Ok(Mode::Real)
    } else if uid == user.effective {
        Ok(Mode::Effective)
    } else {
        Err(Error::new(
            Mode::Existing,
            Errno::EINVAL,
            "current uid unknown",
        ))
    }
}

/// This is a thread-safe wrapper that sets the mode, runs the closure/expression,
/// then returns to the mode before the call.
///
/// You can use this in multi-threaded
/// environments, and it is guaranteed the content of the closure/expression will
/// be run under the requested Mode.
#[macro_export]
macro_rules! run_as {
    ($mode:path, $ret:ty, $body:block) => {{
        {
            let _lock = user::UserScope::new($mode);
            (|| -> $ret { $body })()
        }
    }};

    ($mode:path, $body:block) => {{
        {
            let _lock = user::UserScope::new($mode);
            (|| $body)()
        }
    }};

    ($mode:path, $expr:expr) => {{
        {
            let _lock = user::UserScope::new($mode);
            $expr
        }
    }};
}

#[macro_export]
macro_rules! as_real {
    ($expr:expr) => {{ user::run_as!(user::Mode::Real, { $expr }) }};
    ($ret:ty, $body:block) => {{ user::run_as!(user::Mode::Real, $ret, $body) }};
    ($body:block) => {{ user::run_as!(user::Mode::Real, $body) }};
}

#[macro_export]
macro_rules! as_effective {
    ($expr:expr) => {{ user::run_as!(user::Mode::Effective, { $expr }) }};
    ($ret:ty, $body:block) => {{ user::run_as!(user::Mode::Effective, $ret, $body) }};
    ($body:block) => {{ user::run_as!(user::Mode::Effective, $body) }};
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{Mode, UserScope};
    use std::{sync::mpsc, thread, time::Duration};

    /// Regression test for a deadlock in `UserScope`
    #[test]
    fn drop_wakes_parked_waiters() {
        let (owned_tx, owned_rx) = mpsc::channel();
        let (coop_tx, coop_rx) = mpsc::channel();
        let (go1_tx, go1_rx) = mpsc::channel();
        let (go2_tx, go2_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        let _t1 = thread::spawn(move || {
            let _real = UserScope::new(Mode::Real);
            owned_tx.send(()).unwrap();
            go1_rx.recv().unwrap();
            let _effective = UserScope::new(Mode::Effective);
            done_tx.send(()).unwrap();
        });

        let _t2 = thread::spawn(move || {
            let _coop = UserScope::new(Mode::Real);
            coop_tx.send(()).unwrap();
            go2_rx.recv().unwrap();
        });

        owned_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("thread 1 failed to acquire its first scope");
        coop_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("thread 2 failed to cooperate");

        go1_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(100));
        go2_tx.send(()).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("thread 1 deadlocked while acquiring a nested mode");
    }
}

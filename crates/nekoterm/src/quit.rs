//! The order of an app quit, as types.
//!
//! A quit is a sequence that only moves forward:
//!
//! 1. `Running`: nothing started (a quit question that is cancelled never leaves this step).
//! 2. `Snapshot`: everything the next start restores is read from the live windows (the saved
//!    session, the tabs of an update restart, window places). Tabs and tmux gateways are intact.
//! 3. `Teardown`: windows shut down (tmux gateways detach, transfers are cancelled, SFTP closes).
//! 4. `Exit`: the restart file is written, the installer starts, the process ends.
//!
//! Audit 3 T1 was a restore file written after the tmux gateways were torn down (its tmux tabs
//! came back as plain shells). It was fixed by moving a line; the order was a convention. Here
//! it is enforced: [`SnapshotTaken`] can only be made by [`start`], after the snapshot step, and
//! [`Effects::teardown`] receives it by reference, so no teardown can run without one. A second
//! request finds the step past `Running` and does nothing, so teardown runs once.
//!
//! The one function [`start`] is the glue the app runs; `quit/tests/model.rs` drives the same
//! function with a recording stand-in for the windows.

use std::cell::Cell;
use std::rc::Rc;

/// Where a quit is. Ordered: a step only moves to a later one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(crate) enum QuitStep {
    #[default]
    Running,
    Snapshot,
    Teardown,
    Exit,
}

/// The app's quit step. Cheap to clone (all clones share the step), so the code that runs the
/// steps can hold a clone while it also holds the app context that owns the original.
#[derive(Debug, Clone, Default)]
pub(crate) struct Quit(Rc<Cell<QuitStep>>);

impl Quit {
    pub(crate) fn step(&self) -> QuitStep {
        self.0.get()
    }

    /// True from the moment the snapshot step starts: the quit is committed.
    pub(crate) fn is_quitting(&self) -> bool {
        self.step() != QuitStep::Running
    }

    /// A quit in progress, for tests.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn begin_for_test(&self) {
        self.0.set(QuitStep::Teardown);
    }

    /// Move forward. A move to the same or an earlier step is a bug and is refused.
    fn advance(&self, to: QuitStep) {
        debug_assert!(self.step() < to, "quit step {:?} -> {to:?}", self.step());
        if self.step() < to {
            self.0.set(to);
        }
    }
}

/// Proof that the snapshot step ran, holding what it read. Only [`start`] makes one.
#[derive(Debug)]
pub(crate) struct SnapshotTaken<S> {
    value: S,
}

impl<S> SnapshotTaken<S> {
    #[cfg(test)]
    pub(crate) fn value(&self) -> &S {
        &self.value
    }

    /// The last step: gives back what the snapshot read, for the writes that come after the
    /// windows are gone (the restart file).
    pub(crate) fn exit(self, quit: &Quit) -> S {
        quit.advance(QuitStep::Exit);
        self.value
    }
}

/// What the app does at each step. The real one acts on the windows; the model test records.
pub(crate) trait Effects {
    type Snap;
    type Waits;

    /// An update install only: may the installer start? `Err` is told to the person; nothing has
    /// changed, the app keeps running.
    fn commit_install(&mut self) -> Result<(), String>;

    /// Read and save everything the next start restores. Runs with all windows intact.
    fn snapshot(&mut self) -> Self::Snap;

    /// Shut every window down. Needs the proof that [`Effects::snapshot`] ran.
    fn teardown(&mut self, proof: &SnapshotTaken<Self::Snap>) -> Self::Waits;
}

/// What [`start`] did.
#[derive(Debug)]
pub(crate) enum Start<S, W> {
    /// A quit is already under way: nothing was done.
    Already,
    /// The install may not start; shown to the person. Nothing was done.
    Refused(String),
    /// Snapshot and teardown ran. The caller waits for `waits`, then calls
    /// [`SnapshotTaken::exit`].
    Began { taken: SnapshotTaken<S>, waits: W },
}

/// Run the quit up to the end of the teardown request: commit (install only), snapshot, teardown.
pub(crate) fn start<E: Effects>(
    quit: &Quit,
    install: bool,
    effects: &mut E,
) -> Start<E::Snap, E::Waits> {
    if quit.is_quitting() {
        return Start::Already;
    }
    if install && let Err(why) = effects.commit_install() {
        return Start::Refused(why);
    }
    quit.advance(QuitStep::Snapshot);
    let taken = SnapshotTaken {
        value: effects.snapshot(),
    };
    quit.advance(QuitStep::Teardown);
    let waits = effects.teardown(&taken);
    Start::Began { taken, waits }
}

#[cfg(test)]
mod tests {
    mod model;
}

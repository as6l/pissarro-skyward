//! Deciding what an FTP login may try, keeping the screen lock safe.
//!
//! A wrong password cannot simply be checked against a hash here: proving
//! it means asking the secure world, which counts guesses and will hold off
//! after too many. So the gate is deliberately tight while the data is
//! closed — two tries in total, kept across a restart — and only opens up
//! once something has actually unlocked the data. After that the password
//! is held in memory and compared here, with a short rate limit, and no
//! further call is made to the secure world.
//!
//! This module knows nothing about files or the network. The caller keeps
//! [`Gate::failures`] wherever it survives a restart, runs the unlock a
//! [`Verdict::TryUnlock`] asks for, and tells the gate how it went.

use std::collections::VecDeque;
use std::time::Duration;

/// How wrong a login may go while the data is still closed. Two, not more:
/// a wrong try reaches the secure world, and a client that retries on its
/// own must not be able to use up the lock's allowance.
pub const CLOSED_TRIES: u32 = 2;
/// How many comparison tries a minute an unlocked gate allows. These never
/// reach the secure world — the password is already in memory — so the
/// limit only keeps the gate cheap to defend.
pub const OPEN_TRIES: usize = 8;
/// After this many wrong passwords in a row, the gate tightens to a much
/// smaller allowance until one right password forgives them.
pub const STRIKE_LIMIT: u32 = 30;
/// The tightened allowance once [`STRIKE_LIMIT`] wrong ones came in a row.
pub const LIMITED_TRIES: usize = 2;
/// The window those comparison tries are counted over.
pub const WINDOW: Duration = Duration::from_secs(60);

/// What the caller should do after a password comes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The data is already open and the password matches; let them in.
    Allow,
    /// The data is already open and the password does not match.
    Wrong,
    /// Too many tries in the window; come back later.
    Slow,
    /// Two wrong tries while closed; only unlocking at the recovery screen
    /// will let FTP try again.
    Locked,
    /// Run the unlock with this password and report back.
    TryUnlock,
}

/// The gate's memory. `failures` is left to the caller to keep across a
/// restart; everything else lives only while the recovery runs.
#[derive(Debug, Clone, Default)]
pub struct Gate {
    /// Wrong tries made while the data was closed, and never yet forgiven
    /// by a successful unlock. Kept across restarts by the caller.
    failures: u32,
    /// The password of a successful unlock, held only in memory.
    secret: Option<Vec<u8>>,
    /// When recent comparisons were, so they can be counted over a window.
    tries: VecDeque<u64>,
    /// Wrong passwords since the last right one. Once this reaches
    /// [`STRIKE_LIMIT`] the allowance drops to [`LIMITED_TRIES`] a minute
    /// until one right password clears it.
    strikes: u32,
}

impl Gate {
    /// A gate that remembers how many closed tries were already spent.
    pub fn with_failures(failures: u32) -> Gate {
        Gate { failures, ..Gate::default() }
    }

    /// The closed tries spent so far, for the caller to keep.
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// Whether a password is already held, meaning the data is open and
    /// comparisons happen here rather than in the secure world.
    pub fn has_secret(&self) -> bool {
        self.secret.is_some()
    }

    /// Judge a password that just came in. `now` is milliseconds on a clock
    /// that does not stop when the phone sleeps. When this returns
    /// [`Verdict::TryUnlock`], the caller runs the unlock and then calls
    /// [`Gate::unlocked`] or [`Gate::wrong_unlock`].
    pub fn check(&mut self, password: &[u8], now: u64) -> Verdict {
        if self.secret.is_none() {
            if self.failures >= CLOSED_TRIES {
                return Verdict::Locked;
            }
            // Spend the try now, before the caller runs the slow unlock, so
            // concurrent logins cannot all pass this check and make many
            // more than two attempts at the secure world. A success clears
            // the count; a failure leaves it spent.
            self.failures = self.failures.saturating_add(1);
            return Verdict::TryUnlock;
        }
        // Drop comparisons older than the window before counting.
        while self.tries.front().is_some_and(|at| now.saturating_sub(*at) >= WINDOW.as_millis() as u64) {
            self.tries.pop_front();
        }
        // Many wrong passwords in a row tighten the allowance until one
        // right one forgives them.
        let allowance = if self.strikes >= STRIKE_LIMIT { LIMITED_TRIES } else { OPEN_TRIES };
        if self.tries.len() >= allowance {
            return Verdict::Slow;
        }
        self.tries.push_back(now);
        if self.secret.as_deref() == Some(password) {
            self.strikes = 0;
            Verdict::Allow
        } else {
            self.strikes = self.strikes.saturating_add(1);
            Verdict::Wrong
        }
    }

    /// An unlock succeeded with this password: remember it in memory only,
    /// and forgive the closed tries that came before it.
    pub fn unlocked(&mut self, password: &[u8]) {
        self.secret = Some(password.to_vec());
        self.failures = 0;
        self.tries.clear();
        self.strikes = 0;
    }

    /// An unlock was refused. The try was already spent when [`Gate::check`]
    /// granted it, so there is nothing to add here; a success clears them.
    pub fn wrong_unlock(&mut self) {}

    /// Forget the held password, as erasing the data does.
    pub fn forget(&mut self) {
        self.secret = None;
        self.tries.clear();
        self.failures = 0;
        self.strikes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn while_closed_only_two_unlock_tries_are_given_and_they_survive_a_restart() {
        let mut gate = Gate::default();
        assert_eq!(gate.check(b"one", 0), Verdict::TryUnlock);
        gate.wrong_unlock();
        assert_eq!(gate.failures(), 1);
        // A restart keeps only the count.
        let mut gate = Gate::with_failures(gate.failures());
        assert_eq!(gate.check(b"two", 0), Verdict::TryUnlock);
        gate.wrong_unlock();
        assert_eq!(gate.check(b"three", 0), Verdict::Locked);
        assert_eq!(gate.check(b"four", 0), Verdict::Locked, "still locked after another try");
    }

    #[test]
    fn a_success_forgives_the_closed_tries_and_lets_the_password_be_compared() {
        let mut gate = Gate::with_failures(1);
        assert_eq!(gate.check(b"right", 0), Verdict::TryUnlock);
        gate.unlocked(b"right");
        assert_eq!(gate.failures(), 0, "the closed tries are forgiven");
        assert!(gate.has_secret());
        assert_eq!(gate.check(b"right", 1), Verdict::Allow);
        assert_eq!(gate.check(b"wrong", 2), Verdict::Wrong, "a wrong one is refused without an unlock");
        assert_eq!(gate.check(b"wrong", 3), Verdict::Wrong, "and the secure world is not asked again");
    }

    #[test]
    fn an_open_gate_allows_eight_tries_a_minute() {
        let mut gate = Gate::default();
        gate.unlocked(b"secret");
        // Eight wrong passwords fit in the first minute.
        for at in 0..OPEN_TRIES as u64 {
            assert_eq!(gate.check(b"bad", at * 100), Verdict::Wrong);
        }
        assert_eq!(gate.check(b"secret", 8_000), Verdict::Slow, "the ninth waits");
        // A minute later the window has moved on.
        assert_eq!(gate.check(b"secret", 61_000), Verdict::Allow);
    }

    #[test]
    fn thirty_wrong_in_a_row_tighten_the_gate_until_one_right_opens_it() {
        let mut gate = Gate::default();
        gate.unlocked(b"secret");
        // Feed wrong passwords, a fresh minute each time so the window does
        // not itself hold the count back; thirty strikes accumulate.
        let mut at = 0u64;
        for _ in 0..STRIKE_LIMIT {
            assert_eq!(gate.check(b"bad", at), Verdict::Wrong);
            at += WINDOW.as_millis() as u64 + 1;
        }
        // Now only two tries a minute: two wrong fit, the third waits.
        assert_eq!(gate.check(b"bad", at), Verdict::Wrong);
        assert_eq!(gate.check(b"bad", at + 1), Verdict::Wrong);
        assert_eq!(gate.check(b"secret", at + 2), Verdict::Slow, "the tightened gate holds");
        // One right password forgives the strikes and restores the allowance.
        assert_eq!(gate.check(b"secret", at + WINDOW.as_millis() as u64 + 2), Verdict::Allow);
        for i in 0..OPEN_TRIES {
            assert_eq!(gate.check(b"bad", at + WINDOW.as_millis() as u64 * 2 + 3 + i as u64), Verdict::Wrong);
        }
    }

    #[test]
    fn forgetting_the_password_closes_the_gate_again() {
        let mut gate = Gate::default();
        gate.unlocked(b"secret");
        gate.forget();
        assert!(!gate.has_secret());
        assert_eq!(gate.check(b"secret", 0), Verdict::TryUnlock, "the password must be tried at the screen again");
    }
}

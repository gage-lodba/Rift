//! The two things this crate needs from an async runtime, without naming one.
//!
//! The crate's only async dependency is `reqwest`; `tokio` is a dev-dependency,
//! there for the test harness. Two fixes need a little more than that:
//!
//! * [`SingleFlight`] — a lock that can be held across an `.await`, so that
//!   concurrent cold callers share one bootstrap fetch instead of each making
//!   their own.
//! * [`pause`] — a timer, so that a transient failure is retried after a short
//!   wait rather than on the spot.
//!
//! Both are small enough to write on `std::task` and a std mutex rather than
//! widen the dependency list for them. The std mutexes in here are only ever locked
//! inside `poll`, `drop` or a plain function — never across an `.await`. Should
//! the crate take `tokio` as a normal dependency one day, the gate inside
//! [`SingleFlight`] is `tokio::sync::Mutex` and [`pause`] is
//! `tokio::time::sleep`; nothing else here would change.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

/// Lock `mutex`, recovering the guard if a previous holder panicked.
///
/// Every mutex in this module guards a flag, a counter or a list of wakers: no
/// invariant a panic could leave half-updated, so carrying on is strictly
/// better than turning one panic into a panic in every later request.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Gate: a lock held across an await
// ---------------------------------------------------------------------------

/// A lock that may be held across an `.await`.
///
/// Deliberately minimal — no fairness, no poisoning. Release wakes *every*
/// waiter and lets them race for the gate again: a waiter that was dropped
/// while it waited (a cancelled request) then costs one spurious wake-up
/// instead of swallowing the only wake-up there was, which is the bug a
/// wake-one queue has to work much harder to avoid. The callers here are a
/// handful of requests at cold start, so the herd is a few futures.
struct Gate {
    state: Mutex<GateState>,
}

struct GateState {
    held: bool,
    /// Wakers of the futures that found the gate held. Drained on release.
    waiting: Vec<Waker>,
}

impl Gate {
    const fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                held: false,
                waiting: Vec::new(),
            }),
        }
    }

    /// Wait for the gate; it stays held until the returned guard is dropped.
    fn enter(&self) -> Enter<'_> {
        Enter { gate: self }
    }
}

/// The future returned by [`Gate::enter`].
struct Enter<'a> {
    gate: &'a Gate,
}

impl<'a> Future for Enter<'a> {
    type Output = Held<'a>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = lock(&self.gate.state);
        if state.held {
            // Registered under the same lock the release takes, so a release
            // cannot slip between "saw it held" and "is on the list". One entry
            // per task: several futures polled by one task share its waker.
            if !state
                .waiting
                .iter()
                .any(|waker| waker.will_wake(cx.waker()))
            {
                state.waiting.push(cx.waker().clone());
            }
            return Poll::Pending;
        }
        state.held = true;
        Poll::Ready(Held { gate: self.gate })
    }
}

/// Proof that the gate is held; dropping it releases the gate.
struct Held<'a> {
    gate: &'a Gate,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let waiting = {
            let mut state = lock(&self.gate.state);
            state.held = false;
            std::mem::take(&mut state.waiting)
        };
        // Woken after the lock is gone: a waker may poll its task on the spot.
        for waker in waiting {
            waker.wake();
        }
    }
}

// ---------------------------------------------------------------------------
// SingleFlight: one fetch shared by everyone who asks while it runs
// ---------------------------------------------------------------------------

/// Makes concurrent callers of one fetch share a single attempt.
///
/// The caller that finds nobody fetching becomes the [`Lead`] and does the
/// work. Everyone who asks while it runs waits, and then takes what that fetch
/// left behind — the cached value, or its failure — instead of fetching again.
///
/// Sharing the *failure* is as deliberate as sharing the value. The simpler
/// rule ("wait, re-check the cache, fetch if it is still empty") turns N
/// callers of a failing fetch into N fetches run one after another, so the last
/// of them waits N timeouts where it used to wait one. Sharing does not make
/// any single caller more likely to fail than fetching on its own would — it
/// has exactly the one attempt it would have made — and nothing is remembered:
/// the next call that finds the cache empty and nobody fetching leads a fresh
/// attempt.
pub(crate) struct SingleFlight {
    gate: Gate,
    landed: Mutex<Landed>,
}

/// What the fetches that ran to completion have left behind.
struct Landed {
    /// How many have finished. A cancelled one never counts.
    count: u64,
    /// Why the most recent one produced nothing, when it did.
    failure: Option<String>,
}

/// What a caller is to do, from [`SingleFlight::turn`].
pub(crate) enum Turn<'a, T> {
    /// The value is there — normally because the fetch this caller waited for
    /// produced it.
    Ready(T),
    /// Nobody is fetching. The caller does, and reports through
    /// [`Lead::landed`] when the fetch has run to completion.
    Lead(Lead<'a>),
    /// The fetch this caller waited for finished and left nothing usable; the
    /// string is why. That failure is this caller's too.
    Failed(String),
}

impl SingleFlight {
    pub(crate) const fn new() -> Self {
        Self {
            gate: Gate::new(),
            landed: Mutex::new(Landed {
                count: 0,
                failure: None,
            }),
        }
    }

    /// Wait for a turn at the fetch `ready` is the cache lookup for.
    ///
    /// `ready` is consulted once the gate is held, so it sees whatever the
    /// fetch ahead of this caller stored. Callers keep their own lock-free fast
    /// path in front of this; `turn` is the slow path for a cold cache.
    pub(crate) async fn turn<T>(&self, ready: impl Fn() -> Option<T>) -> Turn<'_, T> {
        let before = lock(&self.landed).count;
        let held = self.gate.enter().await;
        if let Some(value) = ready() {
            return Turn::Ready(value);
        }
        let landed = lock(&self.landed);
        if landed.count != before {
            // A fetch finished while this caller waited, and there is still
            // nothing to use: it failed, or what it fetched is already gone.
            return Turn::Failed(
                landed
                    .failure
                    .clone()
                    .unwrap_or_else(|| "it produced nothing usable".to_owned()),
            );
        }
        drop(landed);
        Turn::Lead(Lead {
            flight: self,
            _held: held,
        })
    }
}

/// The caller doing the fetch. Holds the gate until dropped.
///
/// Dropping it *without* calling [`Lead::landed`] is what happens when the
/// leading request is cancelled mid-fetch. That is not an outcome anyone can
/// share, so it does not count as one: the next waiter simply becomes the lead.
///
/// Like any lock held across an `.await`, it is only as live as the future
/// holding it: a lead that is kept but never polled again holds everyone behind
/// it. The fetches made under it are bounded by the HTTP client's timeouts, so
/// a lead that *is* being driven always ends.
pub(crate) struct Lead<'a> {
    flight: &'a SingleFlight,
    _held: Held<'a>,
}

impl Lead<'_> {
    /// The fetch ran to completion. `failure` says why it left nothing to use,
    /// when it did; the callers that waited for it receive that text.
    pub(crate) fn landed(self, failure: Option<String>) {
        let mut landed = lock(&self.flight.landed);
        landed.count += 1;
        landed.failure = failure;
        // `landed` is released before `self`, so the gate opens on a count that
        // already includes this fetch: no waiter can mistake itself for a lead.
    }
}

// ---------------------------------------------------------------------------
// pause: a timer
// ---------------------------------------------------------------------------

/// Resolve after `duration`, without blocking the thread that polls it.
///
/// A short-lived thread does the waiting. That is one thread per pause, which
/// is the right trade for where this is used: once per transiently failed
/// request, never on a success path. If the thread cannot be started the pause
/// is skipped — a retry that comes too early beats one that never comes.
pub(crate) fn pause(duration: Duration) -> Pause {
    let shared = Arc::new(Mutex::new(PauseState {
        elapsed: false,
        waker: None,
    }));
    let timer = Arc::clone(&shared);
    let started = std::thread::Builder::new()
        .name("rift-ytmusic-pause".to_owned())
        .spawn(move || {
            std::thread::sleep(duration);
            let waker = {
                let mut state = lock(&timer);
                state.elapsed = true;
                state.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        });
    if started.is_err() {
        lock(&shared).elapsed = true;
    }
    Pause { shared }
}

/// The future returned by [`pause`].
pub(crate) struct Pause {
    shared: Arc<Mutex<PauseState>>,
}

struct PauseState {
    elapsed: bool,
    waker: Option<Waker>,
}

impl Future for Pause {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut state = lock(&self.shared);
        if state.elapsed {
            return Poll::Ready(());
        }
        // Replaced on every poll: the future may have moved to another task
        // since the last one, and only the latest waker is worth waking.
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;
    use std::time::Instant;

    use super::*;

    /// A waker that counts how often it was woken.
    #[derive(Default)]
    struct CountingWaker(AtomicUsize);

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl CountingWaker {
        fn woken(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// The gate itself, polled by hand so every step is deterministic: one
    /// holder at a time, every waiter woken on release, and no way to strand
    /// one.
    #[test]
    fn the_gate_admits_one_holder_and_wakes_every_waiter_on_release() {
        let gate = Gate::new();
        let (first, second) = (
            Arc::new(CountingWaker::default()),
            Arc::new(CountingWaker::default()),
        );
        let (first_waker, second_waker) = (Waker::from(first.clone()), Waker::from(second.clone()));
        fn poll<'a>(future: &mut Pin<Box<Enter<'a>>>, waker: &Waker) -> Poll<Held<'a>> {
            future.as_mut().poll(&mut Context::from_waker(waker))
        }

        let Poll::Ready(held) = poll(&mut Box::pin(gate.enter()), &first_waker) else {
            panic!("a free gate must be entered at once");
        };

        let mut a = Box::pin(gate.enter());
        let mut b = Box::pin(gate.enter());
        assert!(poll(&mut a, &first_waker).is_pending());
        assert!(poll(&mut b, &second_waker).is_pending());
        // Polled again by the same task: still one entry for it, so the list
        // cannot grow by a waker per poll.
        assert!(poll(&mut a, &first_waker).is_pending());
        assert_eq!(lock(&gate.state).waiting.len(), 2);
        assert_eq!((first.woken(), second.woken()), (0, 0));

        drop(held);
        assert_eq!(
            (first.woken(), second.woken()),
            (1, 1),
            "release wakes every waiter, not just one"
        );

        // Whichever is polled first gets in; the other waits again and is woken
        // by *that* holder's release.
        let Poll::Ready(held) = poll(&mut b, &second_waker) else {
            panic!("the gate was released");
        };
        assert!(poll(&mut a, &first_waker).is_pending());
        drop(held);
        assert_eq!(first.woken(), 2);
        assert!(poll(&mut a, &first_waker).is_ready());
    }

    /// A waiter that is dropped while it waits — a cancelled request — must not
    /// take the wake-up with it.
    #[test]
    fn a_dropped_waiter_does_not_swallow_the_wake_up() {
        let gate = Gate::new();
        let (gone, patient) = (
            Arc::new(CountingWaker::default()),
            Arc::new(CountingWaker::default()),
        );
        let (gone_waker, patient_waker) = (Waker::from(gone), Waker::from(patient.clone()));

        let Poll::Ready(held) = Box::pin(gate.enter())
            .as_mut()
            .poll(&mut Context::from_waker(&patient_waker))
        else {
            panic!("a free gate must be entered at once");
        };
        let mut cancelled = Box::pin(gate.enter());
        let mut waiting = Box::pin(gate.enter());
        assert!(cancelled
            .as_mut()
            .poll(&mut Context::from_waker(&gone_waker))
            .is_pending());
        assert!(waiting
            .as_mut()
            .poll(&mut Context::from_waker(&patient_waker))
            .is_pending());
        drop(cancelled);

        drop(held);
        assert_eq!(patient.woken(), 1, "the surviving waiter is still woken");
        assert!(waiting
            .as_mut()
            .poll(&mut Context::from_waker(&patient_waker))
            .is_ready());
    }

    /// One fetch for any number of callers that ask while it runs (B12).
    ///
    /// `join!` polls every caller before the lead's fetch completes, which is
    /// exactly the cold start this exists for. Without the flight each of them
    /// finds the cache empty and fetches for itself.
    #[tokio::test]
    async fn concurrent_callers_share_one_fetch() {
        let flight = SingleFlight::new();
        let cache: Mutex<Option<u32>> = Mutex::new(None);
        let fetches = AtomicUsize::new(0);

        let call = || async {
            match flight.turn(|| *lock(&cache)).await {
                Turn::Ready(value) => value,
                Turn::Lead(lead) => {
                    fetches.fetch_add(1, Ordering::SeqCst);
                    // Give up the thread mid-fetch, as a network round trip
                    // would, so the other callers arrive while this one runs.
                    tokio::task::yield_now().await;
                    *lock(&cache) = Some(7);
                    lead.landed(None);
                    7
                }
                Turn::Failed(why) => panic!("the fetch succeeded, yet a caller saw {why:?}"),
            }
        };

        assert_eq!(
            tokio::join!(call(), call(), call(), call(), call()),
            (7, 7, 7, 7, 7)
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
    }

    /// A failed fetch is shared by the callers that waited for it, and then
    /// forgotten: the next call tries again.
    ///
    /// Both halves matter. Without the sharing, N callers of a failing fetch
    /// queue up N fetches one after another; with remembering, one bad response
    /// would be final for the process.
    #[tokio::test]
    async fn a_failed_fetch_is_shared_by_its_waiters_and_then_forgotten() {
        let flight = SingleFlight::new();
        let fetches = AtomicUsize::new(0);

        let call = || async {
            match flight.turn(|| None::<u32>).await {
                Turn::Ready(value) => format!("ready {value}"),
                Turn::Lead(lead) => {
                    let attempt = fetches.fetch_add(1, Ordering::SeqCst) + 1;
                    tokio::task::yield_now().await;
                    lead.landed(Some(format!("attempt {attempt} failed")));
                    "led".to_owned()
                }
                Turn::Failed(why) => why,
            }
        };

        // Which of the three leads is the executor's business; that exactly one
        // does, and the other two take its failure, is the contract.
        let (a, b, c) = tokio::join!(call(), call(), call());
        let mut outcomes = [a, b, c];
        outcomes.sort();
        assert_eq!(
            outcomes,
            ["attempt 1 failed", "attempt 1 failed", "led"],
            "the waiters take the lead's failure instead of fetching again"
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        // Nothing was remembered: a later call leads an attempt of its own.
        assert_eq!(call().await, "led");
        assert_eq!(fetches.load(Ordering::SeqCst), 2);
    }

    /// A lead that is dropped mid-fetch (its request was cancelled) has no
    /// outcome to share, so the next waiter fetches instead of failing.
    #[tokio::test]
    async fn a_cancelled_lead_hands_the_fetch_to_the_next_waiter() {
        let flight = SingleFlight::new();

        let Turn::Lead(lead) = flight.turn(|| None::<u32>).await else {
            panic!("the first caller leads");
        };
        let waiter = flight.turn(|| None::<u32>);
        let mut waiter = std::pin::pin!(waiter);
        assert!(
            futures_poll(waiter.as_mut()).is_pending(),
            "a second caller waits while the first is fetching"
        );

        drop(lead);
        assert!(
            matches!(waiter.await, Turn::Lead(_)),
            "nothing landed, so the waiter leads rather than sharing a failure"
        );
    }

    /// Poll a future once with a waker that does nothing.
    fn futures_poll<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    /// The pause really waits, and really wakes the task that is waiting on it.
    #[tokio::test]
    async fn a_pause_waits_out_its_duration_and_then_resumes() {
        let wait = Duration::from_millis(30);
        let started = Instant::now();
        pause(wait).await;
        assert!(
            started.elapsed() >= wait,
            "resumed after {:?}, before the {wait:?} it was asked for",
            started.elapsed()
        );

        // An elapsed pause is ready however late it is first polled.
        let late = pause(Duration::ZERO);
        std::thread::sleep(Duration::from_millis(20));
        late.await;
    }
}

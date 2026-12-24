// screenpipe — AI that knows everything you've seen, said, or heard
// https://screenpipe.com

//! Share permission-sensitive ScreenCaptureKit requests across displays.
//! The native callback owns admission: cancelling a timed-out Rust waiter
//! doesn't dismiss an outstanding macOS authorization sheet.

use anyhow::{anyhow, ensure, Result};
use cidre::{arc, sc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

static ACCESS: Access = Access(Mutex::new(None));

// A lapsed grant can still pass both preflights. Only the topology watcher
// may retry after SCK explicitly rejects us, never the per-frame producers.
static NATIVE_DENIAL: AtomicBool = AtomicBool::new(false);

pub(crate) fn enumeration_result(granted: bool) {
    NATIVE_DENIAL.store(!granted, Ordering::Release);
}

fn observe_error(error: Option<&cidre::ns::Error>, grant: &Semaphore) {
    // SCStreamErrorUserDeclined
    if !grant.is_closed() && error.is_some_and(|e| e.code() == -3801) {
        enumeration_result(false);
    }
}

fn capture_allowed() -> Result<()> {
    ensure!(
        !NATIVE_DENIAL.load(Ordering::Acquire),
        "ScreenCaptureKit denied access; waiting for successful display enumeration"
    );
    Ok(())
}

struct Access(Mutex<Option<Arc<Semaphore>>>);

impl Access {
    // Retire the old grant on revocation. A callback from before the
    // revocation cannot release a newer request or strand a new grant.
    fn session(&self, granted: bool) -> Result<Arc<Semaphore>> {
        let mut current = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !granted {
            if let Some(previous) = current.take() {
                previous.close();
            }
            anyhow::bail!("waiting for usable Screen Recording permission");
        }
        Ok(current
            .get_or_insert_with(|| Arc::new(Semaphore::new(1)))
            .clone())
    }
}

fn session() -> Result<Arc<Semaphore>> {
    ensure!(
        !screenpipe_config::screen_is_locked(),
        "display session locked"
    );
    ACCESS.session(screenpipe_core::permissions::screen_capture_preflight())
}

pub(crate) fn check() -> Result<()> {
    session()?;
    capture_allowed()
}

pub(crate) async fn enter() -> Result<OwnedSemaphorePermit> {
    let gate = session()?;
    if let Ok(permit) = gate.clone().try_acquire_owned() {
        return Ok(permit);
    }
    let permit = gate.acquire_owned().await?;
    // A queued operation may have crossed a lock or revocation.
    session()?;
    Ok(permit)
}

fn completion<T>(
    permit: OwnedSemaphorePermit,
) -> (impl FnMut(Result<T>), oneshot::Receiver<Result<T>>) {
    let (tx, rx) = oneshot::channel();
    let mut pending = Some((permit, tx));
    (
        move |result| {
            if let Some((permit, tx)) = pending.take() {
                drop(permit);
                let _ = tx.send(result);
            }
        },
        rx,
    )
}

pub(crate) async fn content() -> Result<arc::R<sc::ShareableContent>> {
    let permit = enter().await?;
    capture_allowed()?;
    let grant = permit.semaphore().clone();
    let (mut complete, rx) = completion(permit);
    sc::ShareableContent::current_with_ch(move |content, error| {
        observe_error(error, &grant);
        complete(
            content
                .map(|c| c.retained())
                .ok_or_else(|| anyhow!("SCShareableContent: {error:?}")),
        );
    });
    rx.await?
}

/// The permission grant a request was admitted under.
pub(crate) type Grant = Arc<Semaphore>;

/// Returns the grant the stream started under.
pub(crate) async fn start(stream: &sc::Stream) -> Result<Grant> {
    let permit = enter().await?;
    capture_allowed()?;
    let grant = permit.semaphore().clone();
    let observed = grant.clone();
    let (mut complete, rx) = completion(permit);
    stream.start_with_ch(move |error| {
        observe_error(error, &observed);
        complete(start_result(error));
    });
    rx.await??;
    Ok(grant)
}

fn start_result(error: Option<&cidre::ns::Error>) -> Result<()> {
    match error {
        None => Ok(()),
        Some(e) => Err(anyhow!("SCStream: {e:?}")),
    }
}

/// The one optional replacement start a display slot may have outstanding.
/// Only the native completion releases it, so a start that never completes
/// cannot be followed by another one, whatever the Rust deadline does.
pub(crate) struct ReplacementClaim(Arc<AtomicBool>);

impl ReplacementClaim {
    pub(crate) fn take(outstanding: &Arc<AtomicBool>) -> Result<Self> {
        ensure!(
            !outstanding.swap(true, Ordering::AcqRel),
            "a replacement stream start is still outstanding"
        );
        Ok(Self(outstanding.clone()))
    }
}

impl Drop for ReplacementClaim {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

type Waiter<T> = oneshot::Receiver<Result<T>>;

/// Completion of a replacement admitted under `live`, the grant the running
/// stream started under. Unlike `completion`, it does not own admission: the
/// caller releases the permit once the native start is issued, so a slow
/// replacement never blocks enumeration or publication. The claim and `keep`
/// (the started stream) are held until native completion; a late success
/// whose waiter is gone is stopped by dropping `keep`, never promoted.
/// `still_live` is whether the source being replaced is still the slot's live
/// source after admission; without one, only an ordinary start may run.
fn replacement_completion<T, K>(
    admitted: &Grant,
    live: &Grant,
    still_live: bool,
    claim: ReplacementClaim,
    keep: K,
) -> Result<(impl FnMut(Result<T>), Waiter<T>)> {
    ensure!(
        Arc::ptr_eq(admitted, live) && !live.is_closed(),
        "screen capture grant changed since the live stream started"
    );
    ensure!(still_live, "the stream being replaced is no longer live");
    let (tx, rx) = oneshot::channel();
    let mut pending = Some((claim, keep, tx));
    Ok((
        move |result| {
            if let Some((claim, keep, tx)) = pending.take() {
                let _ = tx.send(result);
                drop(keep);
                drop(claim);
            }
        },
        rx,
    ))
}

/// Start a replacement for a stream already running under `live`. Admission,
/// lock, permission and native-denial checks are those of every start.
/// `still_live` returns a guard only while the source being replaced is live;
/// it is held across the native dispatch so retirement cannot slip between
/// the check and the start, and released before completion is awaited.
pub(crate) async fn start_replacement<K: 'static, G>(
    stream: &sc::Stream,
    live: &Grant,
    still_live: impl FnOnce() -> Option<G>,
    outstanding: &Arc<AtomicBool>,
    keep: K,
) -> Result<Grant> {
    let claim = ReplacementClaim::take(outstanding)?;
    let permit = enter().await?;
    capture_allowed()?;
    let grant = permit.semaphore().clone();
    let observed = grant.clone();
    // Checked while admission is held, and held through dispatch.
    let live_guard = still_live();
    let (mut complete, rx) =
        replacement_completion(&grant, live, live_guard.is_some(), claim, keep)?;
    stream.start_with_ch(move |error| {
        observe_error(error, &observed);
        complete(start_result(error));
    });
    drop(live_guard);
    drop(permit);
    rx.await??;
    Ok(grant)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_positive_preflight_cannot_override_native_denial() {
        enumeration_result(false);
        assert!(capture_allowed().is_err());
        enumeration_result(true);
        assert!(capture_allowed().is_ok());
    }

    #[tokio::test]
    async fn timeout_does_not_admit_another_request_before_native_completion() {
        let access = Arc::new(Semaphore::new(1));
        let (mut complete, rx) = completion(access.clone().acquire_owned().await.unwrap());
        drop(rx);
        assert!(access.try_acquire().is_err());
        complete(Ok(()));
        assert!(access.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn held_replacement_completion_admits_others_but_no_second_replacement() {
        let grant = Arc::new(Semaphore::new(1));
        let outstanding = Arc::new(AtomicBool::new(false));
        let permit = grant.clone().acquire_owned().await.unwrap();
        let claim = ReplacementClaim::take(&outstanding).unwrap();
        let kept = Arc::new(());
        let (mut complete, rx) =
            replacement_completion::<(), _>(permit.semaphore(), &grant, true, claim, kept.clone())
                .unwrap();
        // start_replacement releases admission once the native start is issued.
        drop(permit);
        assert!(grant.try_acquire().is_ok());
        // The Rust deadline gives up; the native start is still outstanding.
        drop(rx);
        assert!(ReplacementClaim::take(&outstanding).is_err());
        assert_eq!(Arc::strong_count(&kept), 2);
        // Late success: the stream is released (stopped) and a retry may run.
        complete(Ok(()));
        assert_eq!(Arc::strong_count(&kept), 1);
        assert!(ReplacementClaim::take(&outstanding).is_ok());
    }

    #[tokio::test]
    async fn ordinary_start_holds_admission_until_native_completion() {
        let grant = Arc::new(Semaphore::new(1));
        let (mut complete, _rx) = completion::<()>(grant.clone().acquire_owned().await.unwrap());
        assert!(grant.try_acquire().is_err());
        complete(Ok(()));
        assert!(grant.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn replacement_needs_the_live_streams_grant() {
        let gate = Access(Mutex::new(None));
        let live = gate.session(true).unwrap();
        assert!(gate.session(false).is_err());
        let current = gate.session(true).unwrap();
        let outstanding = Arc::new(AtomicBool::new(false));
        let claim = ReplacementClaim::take(&outstanding).unwrap();
        assert!(replacement_completion::<(), _>(&current, &live, true, claim, ()).is_err());
        // A refused replacement leaves the slot free to try again.
        assert!(ReplacementClaim::take(&outstanding).is_ok());
    }

    #[tokio::test]
    async fn replacement_is_abandoned_if_its_source_was_retired_during_admission() {
        let grant = Arc::new(Semaphore::new(1));
        let outstanding = Arc::new(AtomicBool::new(false));
        let claim = ReplacementClaim::take(&outstanding).unwrap();
        // Invalidation or an error removed the source while this waited.
        assert!(replacement_completion::<(), _>(&grant, &grant, false, claim, ()).is_err());
        assert!(ReplacementClaim::take(&outstanding).is_ok());
    }

    #[tokio::test]
    async fn revocation_blocks_retries_and_grant_resumes_despite_a_late_callback() {
        let gate = Access(Mutex::new(None));
        let old = gate.session(true).unwrap();
        let (mut late, rx) = completion(old.clone().acquire_owned().await.unwrap());
        drop(rx);
        for _ in 0..3 {
            assert!(gate.session(false).is_err());
        }
        assert!(old.is_closed());
        let new = gate.session(true).unwrap();
        let (mut finish, rx) = completion(new.clone().acquire_owned().await.unwrap());
        late(Ok(()));
        assert!(gate.session(true).unwrap().try_acquire().is_err());
        finish(Ok(42));
        assert_eq!(rx.await.unwrap().unwrap(), 42);
        assert!(new.try_acquire().is_ok());
    }
}

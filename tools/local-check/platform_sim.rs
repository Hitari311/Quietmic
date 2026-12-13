//! The single-instance handover used by updates ("Restart now" starts the new exe, which tells
//! the running one to quit) and by double-clicking the exe while it runs in the tray.
use crate::platform::{handover_from_existing_instance, single_instance};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

#[test]
fn instance_handover_protocol() {
    let first = single_instance().expect("port 47391 busy — is QuietMic's test already running?");
    assert!(single_instance().is_none(), "second lock must fail while the first is held");
    let shows = Arc::new(AtomicU32::new(0));
    let quits = Arc::new(AtomicU32::new(0));
    let (s2, q2) = (shows.clone(), quits.clone());
    first.listen("0.3.1 build aaaaaaa".into(), move || { s2.fetch_add(1, Ordering::Relaxed); }, move || { q2.fetch_add(1, Ordering::Relaxed); });
    // Same build launched again → the running one shows its window, the newcomer exits.
    assert!(handover_from_existing_instance("0.3.1 build aaaaaaa").is_none());
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!((shows.load(Ordering::Relaxed), quits.load(Ordering::Relaxed)), (1, 0));
    // A different build (an update) → the running one is told to quit. (Here it doesn't really
    // exit, so the newcomer gives up after waiting ~5 s for the port.)
    let t = std::time::Instant::now();
    assert!(handover_from_existing_instance("0.3.2 build bbbbbbb").is_none());
    assert_eq!(quits.load(Ordering::Relaxed), 1, "running copy must be asked to quit");
    assert!(t.elapsed() >= std::time::Duration::from_secs(4), "newcomer must wait for the old copy to exit");
    drop(first);
}

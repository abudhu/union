#[path = "../../src/clipboard.rs"]
mod clipboard;

use clipboard::Pasteboard;

unsafe extern "C" {
    fn await_sample();
}

fn settle_read() {
    // SAFETY: bounded test-only wait for the synthetic or disposable read.
    unsafe { await_sample() }
    assert!(Pasteboard::idle());
}

fn read_sample(board: &mut Pasteboard) -> Option<(u64, Option<String>)> {
    let first = board.snapshot();
    if first.is_some() {
        return first;
    }
    settle_read();
    board.snapshot()
}

fn main() {
    let limit = std::env::args().nth(1).unwrap().parse::<usize>().unwrap();
    #[cfg(disposable_pasteboard)]
    let _cleanup = {
        assert!(std::env::var("UNION_DISPOSABLE_MAC_PASTEBOARD").as_deref() == Ok("1"));
        ReleaseUnique
    };
    #[cfg(not(disposable_pasteboard))]
    lifecycle(limit);

    let (mut board, mut count) = Pasteboard::connect(true, true, true, limit).unwrap();
    assert!(board.counter() == Some(count));
    let boundary = "é".repeat(limit / 2);
    for text in ["\u{feff}日本語\r\nمرحبا e\u{301} 𝄞", "", &boundary] {
        let next = board.write(count, text, &|| true).unwrap();
        assert!(next != count && board.counter() == Some(next));
        assert!(board.write(count, "stale", &|| true).is_none());
        assert!(board.write(next, "a\0b", &|| true).is_none());
        assert!(
            board
                .write(next, &format!("{boundary}a"), &|| true)
                .is_none()
        );
        let (counter, sample) = read_sample(&mut board).unwrap();
        assert!(counter == next && sample.as_deref() == Some(text));
        count = next;
    }
    #[cfg(not(disposable_pasteboard))]
    races(board, count);
}

#[cfg(disposable_pasteboard)]
struct ReleaseUnique;
#[cfg(disposable_pasteboard)]
impl Drop for ReleaseUnique {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn finish();
        }
        // SAFETY: main thread, exclusively releases the test's unique board.
        unsafe { finish() };
    }
}

#[cfg(not(disposable_pasteboard))]
unsafe extern "C" {
    fn check_state(reads: u32, prepares: u32, writes: u32);
    fn remember_retry();
    fn check_stopped();
    fn tick();
    fn change(fault: u32);
    fn invalid_text(kind: u32);
    fn finish_copy();
    fn block_read();
    fn await_read();
    fn resume_read();
}

#[cfg(not(disposable_pasteboard))]
fn lifecycle(limit: usize) {
    assert!(Pasteboard::connect(false, true, true, limit).is_none());
    assert!(Pasteboard::connect(true, false, false, limit).is_none());
    std::thread::spawn(move || {
        assert!(Pasteboard::connect(true, true, true, limit).is_none());
    })
    .join()
    .unwrap();
    let (mut board, count) = Pasteboard::connect(true, true, false, limit).unwrap();
    assert!(count == 0x100000007);
    assert!(board.write(count, "denied", &|| true).is_none());
    // SAFETY: synchronous test-only calls on the process's main thread.
    unsafe {
        check_state(0, 0, 0);
        drop(board);
        change(0);
        check_state(0, 0, 0);
    }
    let (mut board, next) = Pasteboard::connect(true, false, true, limit).unwrap();
    assert!(next == count + 1);
    assert!(board.snapshot() == Some((next, None)));
    assert!(board.write(next, "revoked", &|| false).is_none());
    // SAFETY: only inspects main-thread synthetic state.
    unsafe { check_state(0, 0, 0) };
}

#[cfg(not(disposable_pasteboard))]
fn races(mut board: Pasteboard, mut count: u64) {
    // SAFETY: fake-only synchronous operations; no borrowed FFI storage.
    unsafe {
        check_state(3, 3, 3);
        count = board.write(count, "same", &|| true).unwrap();
        assert!(board.counter() == Some(count));
        change(0);
        assert!(board.counter() == Some(count + 1));
        let (counter, sample) = read_sample(&mut board).unwrap();
        assert!(counter == count + 1 && sample.as_deref() == Some("same"));
        change(1);
        assert!(read_sample(&mut board).is_none());
        change(2);
        assert!(read_sample(&mut board).is_none());
        for kind in 1..4 {
            invalid_text(kind);
            let (counter, sample) = read_sample(&mut board).unwrap();
            assert!(sample.is_none() && board.counter() == Some(counter));
        }
        check_state(9, 4, 4);
        for fault in [3, 4] {
            change(fault);
            let current = board.counter().unwrap();
            assert!(board.write(current, "conflict", &|| true).is_none());
            assert!(read_sample(&mut board).unwrap().1.as_deref() == Some("other"));
        }
        check_state(11, 6, 5);
        for fault in [5, 6] {
            change(fault);
            let current = board.counter().unwrap();
            assert!(board.write(current, "failure", &|| true).is_none());
            // An uncertain write must not come back as a local copy.
            let (counter, sample) = read_sample(&mut board).unwrap();
            assert!(counter != current && sample.is_none());
        }
        check_state(11, 8, 7);
        // A provider has claimed a new generation but has yet to put data
        // on it. Repeated focus samples must not use up the deferred read.
        invalid_text(0);
        let pending = board.counter().unwrap();
        assert!(read_sample(&mut board).is_none());
        assert!(board.snapshot().is_none());
        check_state(12, 8, 7);
        finish_copy();
        tick();
        let (counter, sample) = read_sample(&mut board).unwrap();
        assert!(counter == pending && sample.as_deref() == Some("delayed"));

        // An actually absent generation settles after exactly one retry.
        invalid_text(0);
        let absent = board.counter().unwrap();
        assert!(read_sample(&mut board).is_none());
        tick();
        assert!(read_sample(&mut board) == Some((absent, None)));
        check_state(15, 8, 7);

        // Authority can disappear inside prepare. Never install or publish
        // data after that cut, even if the native counter still matches.
        let checks = std::cell::Cell::new(0);
        let permitted = || {
            checks.set(checks.get() + 1);
            checks.get() == 1
        };
        assert!(board.write(absent, "revoked", &permitted).is_none());
        assert!(board.snapshot().unwrap().1.is_none());
        // A marker on any item vetoes even a readable plain-text fallback.
        for kind in 4..8 {
            invalid_text(kind);
            let (counter, sample) = read_sample(&mut board).unwrap();
            assert!(sample.is_none() && board.counter() == Some(counter));
        }
        check_state(15, 9, 7);
        invalid_text(8); // Provider adds a marker while servicing the read.
        assert!(read_sample(&mut board).unwrap().1.is_none());
        invalid_text(0);
        assert!(read_sample(&mut board).is_none());
        remember_retry();
        drop(board);
        check_stopped();
        check_state(17, 9, 7);

        let (mut owner, _) = Pasteboard::connect(true, true, true, 32768).unwrap();
        change(9);
        block_read();
        let pending = owner.counter().unwrap();
        assert!(owner.snapshot().is_none());
        await_read();
        assert!(!Pasteboard::idle());
        assert!(owner.counter() == Some(pending) && owner.snapshot().is_none());
        assert!(owner.write(pending, "blocked", &|| true).is_none());
        drop(owner);
        // No waiting for the provider and no live main-thread callback.
        check_stopped();
        assert!(!Pasteboard::idle());
        assert!(Pasteboard::connect(true, true, true, 32768).is_none());
        resume_read();
        settle_read();
        let (owner, baseline) = Pasteboard::connect(true, true, true, 32768).unwrap();
        assert!(baseline == pending && owner.counter() == Some(baseline));
        check_state(18, 9, 7);
    }
}

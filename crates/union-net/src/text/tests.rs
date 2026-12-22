use super::*;
use crate::InputLab;
use std::time::Duration;
use union_core::wire::MAX_CLIPBOARD_TEXT_BYTES;

const BOTH: Directions = Directions {
    send: true,
    receive: true,
};

#[derive(Default)]
struct Board {
    sequence: u64,
    value: Option<String>,
    active: bool,
    begins: usize,
    reads: usize,
    writes: usize,
    race: bool,
    unstable: bool,
    retired: bool,
}

impl Board {
    fn copy(&mut self, text: Option<&str>) {
        self.sequence += 1;
        self.value = text.map(str::to_owned);
    }
}

impl NativeText for Board {
    fn active(&self) -> bool {
        !self.retired
    }
    fn begin(&mut self, _: Directions) -> Option<u64> {
        assert!(!self.active);
        self.active = true;
        self.begins += 1;
        self.counter()
    }
    fn stop(&mut self) {
        self.active = false;
    }
    fn counter(&self) -> Option<u64> {
        assert!(self.active);
        (!self.retired).then_some(self.sequence)
    }
    fn snapshot(&mut self) -> Option<(u64, Option<String>)> {
        assert!(self.active);
        self.reads += 1;
        (!self.unstable).then(|| (self.sequence, self.value.clone()))
    }
    fn write(&mut self, expected: u64, text: &str, allowed: &dyn Fn() -> bool) -> Option<u64> {
        assert!(self.active && allowed());
        if std::mem::take(&mut self.race) {
            self.copy(Some("newer local"));
        }
        if expected != self.sequence {
            return None;
        }
        self.writes += 1;
        self.copy(Some(text));
        Some(self.sequence)
    }
}

struct End {
    sync: TextSync,
    board: Board,
    active: Option<u64>,
    focus: Option<u64>,
}

impl End {
    fn new(link: ClipboardLink, prior: &str) -> Self {
        let mut board = Board::default();
        board.copy(Some(prior));
        Self {
            sync: TextSync::new(link),
            board,
            active: Some(0),
            focus: None,
        }
    }
    fn tick(&mut self) {
        self.sync.tick(self.active, self.focus, &mut self.board);
    }
}

async fn exchange(a: &mut End, b: &mut End) {
    // Virtual time and Quinn's in-memory transport; no socket or native APIs.
    for _ in 0..40 {
        a.tick();
        b.tick();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!a.sync.stats().failed && !b.sync.stats().failed);
}

#[tokio::test(start_paused = true)]
async fn disabled_or_incompatible_peers_do_not_even_baseline_the_native_board() {
    for allow in [
        Directions::default(),
        Directions::parse("to-mac", true).unwrap(),
    ] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, client) = lab.pair().await.unwrap();
        let request = Directions::parse("to-windows", false).unwrap();
        let mut mac = End::new(client.clipboard(request).unwrap(), "before");
        let mut win = host.clipboard(allow).map(|link| End::new(link, "other"));
        for _ in 0..40 {
            mac.tick();
            if let Some(win) = &mut win {
                win.tick();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(mac.board.begins, 0);
        if let Some(win) = &win {
            assert_eq!(win.board.begins, 0);
        }
        assert!(!mac.sync.paste_ready());
        assert!(client.live_info().is_some());
        drop((mac, win, host, client));
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn negotiated_receive_only_never_exports_a_local_copy() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let send = Directions::parse("to-mac", true).unwrap();
    let mut win = End::new(host.clipboard(send).unwrap(), "old");
    let mut mac = End::new(client.clipboard(BOTH).unwrap(), "other");
    exchange(&mut mac, &mut win).await;
    mac.board.copy(Some("must stay local"));
    exchange(&mut mac, &mut win).await;
    assert_eq!((mac.board.reads, win.board.writes), (0, 0));
    assert_eq!(mac.sync.paste(), Some(None));
    win.board.copy(Some("allowed"));
    exchange(&mut mac, &mut win).await;
    assert_eq!(mac.board.value.as_deref(), Some("allowed"));
    drop((mac, win, host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn checkpoint_samples_after_request_before_releasing_the_newer_local_copy() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut win = End::new(host.clipboard(BOTH).unwrap(), "old");
    let mut mac = End::new(
        client
            .clipboard(Directions::parse("to-mac", false).unwrap())
            .unwrap(),
        "other",
    );
    exchange(&mut mac, &mut win).await;
    // The delayed source snapshot can't be acknowledged out of order.
    win.board.copy(Some("racing offer"));
    win.board.unstable = true;
    mac.board.copy(Some("keep local"));
    exchange(&mut win, &mut mac).await;
    win.board.unstable = false;
    exchange(&mut win, &mut mac).await;
    assert_eq!(mac.board.value.as_deref(), Some("keep local"));
    assert_eq!(win.sync.stats().rejected, 1);
    win.board.copy(Some("after checkpoint"));
    exchange(&mut win, &mut mac).await;
    assert_eq!(mac.board.value.as_deref(), Some("after checkpoint"));
    drop((mac, win, host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn late_offer_waits_for_a_new_native_sample_even_if_ready_drains_it() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut win = End::new(host.clipboard(BOTH).unwrap(), "old");
    let mut mac = End::new(client.clipboard(BOTH).unwrap(), "other");
    exchange(&mut mac, &mut win).await;
    let link = win.sync.link.as_mut().unwrap();
    let batch = link.pending().unwrap().unwrap();
    mac.board.copy(Some("late offer"));
    mac.tick();
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if link.pending().unwrap() == Some(1) {
            break;
        }
    }
    win.sync
        .current
        .as_mut()
        .unwrap()
        .turn(link, None, &mut win.board, &mut win.sync.stats, batch)
        .unwrap();
    assert_eq!(win.board.writes, 0);
    assert_eq!(link.pending().unwrap(), Some(1));
    win.board.copy(Some("competing local"));
    exchange(&mut win, &mut mac).await;
    assert_eq!(win.board.value.as_deref(), Some("competing local"));
    assert_eq!(mac.board.value.as_deref(), Some("late offer"));
    drop((mac, win, host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn native_retirement_between_ticks_rebaselines_without_a_stale_paste() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut win = End::new(host.clipboard(BOTH).unwrap(), "old");
    let mut mac = End::new(client.clipboard(BOTH).unwrap(), "other");
    let guard = win.sync.link.as_ref().unwrap().paste_check();
    exchange(&mut mac, &mut win).await;
    mac.board.copy(Some("first"));
    exchange(&mut mac, &mut win).await;
    let stamp = mac.sync.paste().unwrap().unwrap();
    assert_eq!(guard.installed(stamp), Some(win.board.sequence));
    win.board.copy(Some("other app"));
    assert_ne!(guard.installed(stamp), Some(win.board.sequence));
    win.board.retired = true;
    win.tick();
    assert!(!win.sync.stats().failed && !win.board.active);
    assert_eq!(guard.installed(stamp), None);
    win.board.retired = false;
    win.board.copy(Some("during retirement"));
    exchange(&mut mac, &mut win).await;
    assert_eq!(mac.board.writes, 0);
    mac.board.copy(Some("new"));
    exchange(&mut mac, &mut win).await;
    assert_eq!(win.board.value.as_deref(), Some("new"));
    assert_eq!(guard.installed(stamp), None);
    drop((mac, win, host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn conflicting_compare_blocks_paste_in_the_same_turn() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut win = End::new(host.clipboard(BOTH).unwrap(), "old");
    let mut mac = End::new(client.clipboard(BOTH).unwrap(), "other");
    exchange(&mut mac, &mut win).await;
    mac.board.race = true;
    win.board.copy(Some("older"));
    for _ in 0..20 {
        win.tick();
        tokio::time::sleep(Duration::from_millis(10)).await;
        mac.tick();
        if !mac.board.race {
            break;
        }
    }
    assert_eq!(mac.board.value.as_deref(), Some("newer local"));
    assert!(!mac.sync.paste_ready());
    exchange(&mut mac, &mut win).await;
    assert_eq!(win.board.value.as_deref(), Some("newer local"));
    drop((mac, win, host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn actual_pair_shares_only_fresh_changes_once_in_both_directions() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut win = End::new(host.clipboard(BOTH).unwrap(), "prior win");
    let mut mac = End::new(client.clipboard(BOTH).unwrap(), "prior mac");
    mac.focus = Some(1);
    exchange(&mut mac, &mut win).await;
    assert!(mac.sync.stats().paired && win.sync.stats().paired);
    assert_eq!(
        (
            mac.board.reads,
            win.board.reads,
            mac.board.writes,
            win.board.writes
        ),
        (0, 0, 0, 0)
    );
    mac.focus = None;
    let limit = "é".repeat(MAX_CLIPBOARD_TEXT_BYTES as usize / 2);
    for text in ["雪\r\nשלום e\u{301} 𝄞", "雪\r\nשלום e\u{301} 𝄞", "", &limit] {
        mac.board.copy(Some(text));
        mac.tick();
        assert!(!mac.sync.paste_ready());
        exchange(&mut mac, &mut win).await;
        assert_eq!(win.board.value.as_deref(), Some(text));
        assert!(mac.sync.paste_ready());
    }
    assert_eq!(
        (
            mac.sync.stats().sent,
            win.sync.stats().received,
            win.board.reads
        ),
        (4, 4, 0)
    );
    win.board.copy(Some("return"));
    mac.focus = Some(2);
    exchange(&mut mac, &mut win).await;
    assert_eq!(mac.board.value.as_deref(), Some("return"));
    mac.focus = Some(3);
    exchange(&mut mac, &mut win).await;
    assert_eq!(
        (
            mac.board.writes,
            win.board.writes,
            win.board.reads,
            mac.board.reads
        ),
        (1, 4, 1, 4)
    );
    drop((mac, win, host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn pause_cuts_queued_text_and_disconnect_never_restores_old_clipboards() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut a = End::new(host.clipboard(BOTH).unwrap(), "old");
    let mut b = End::new(client.clipboard(BOTH).unwrap(), "other");
    exchange(&mut a, &mut b).await;
    a.board.copy(Some("in flight"));
    a.tick();
    b.active = None;
    exchange(&mut b, &mut a).await;
    assert!(!a.board.active && !b.board.active && !b.sync.paste_ready());
    a.board.copy(Some("paused a"));
    b.board.copy(Some("paused b"));
    exchange(&mut a, &mut b).await;
    b.active = Some(1);
    exchange(&mut b, &mut a).await;
    assert_eq!(
        (
            a.board.writes,
            b.board.writes,
            a.board.begins,
            b.board.begins
        ),
        (0, 0, 2, 2)
    );
    b.board.copy(Some("resumed"));
    exchange(&mut a, &mut b).await;
    assert_eq!(a.board.value.as_deref(), Some("resumed"));
    drop(client);
    b.board.copy(Some("offline"));
    b.tick();
    assert!(!b.board.active && !b.sync.paste_ready());
    assert_eq!(b.board.reads, 1);
    drop((host, a, b));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn desktop_pause_both_ends_rebaseline_before_post_return_copies() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut win = End::new(host.clipboard(BOTH).unwrap(), "w");
    let mut mac = End::new(client.clipboard(BOTH).unwrap(), "m");
    exchange(&mut mac, &mut win).await;
    mac.board.copy(Some("old"));
    exchange(&mut mac, &mut win).await;
    let stamp = mac.sync.paste().unwrap().unwrap();
    let guard = win.sync.link.as_ref().unwrap().paste_check();
    win.active = None;
    win.tick();
    mac.active = None;
    mac.board.copy(Some("masked"));
    win.board.copy(Some("private"));
    for _ in 0..7 {
        exchange(&mut mac, &mut win).await;
    }
    win.active = Some(2);
    exchange(&mut win, &mut mac).await;
    mac.active = Some(0);
    mac.focus = Some(19);
    exchange(&mut mac, &mut win).await;
    assert_eq!(guard.installed(stamp), None);
    assert_eq!((win.board.writes, mac.board.writes), (1, 0));
    win.board.copy(Some("new host"));
    exchange(&mut win, &mut mac).await;
    assert_eq!(mac.board.value.as_deref(), Some("new host"));
    mac.board.copy(Some("new viewer"));
    exchange(&mut mac, &mut win).await;
    assert_eq!(win.board.value.as_deref(), Some("new viewer"));
    assert_eq!(
        guard.installed(mac.sync.paste().unwrap().unwrap()),
        Some(win.board.sequence)
    );
    drop((mac, win, host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn held_text_does_not_block_input_and_acceptance_is_not_a_lease() {
    use crate::{InputReceipt, InteractiveInput};
    use tokio::time::{Instant, timeout};
    use union_core::session::{ClientUpdate, InputEvent};
    #[derive(Default)]
    struct Desktop(Vec<InputEvent>);
    impl InteractiveInput for Desktop {
        fn eligible(&mut self) -> bool {
            true
        }
        fn apply(&mut self, event: InputEvent, cutoff: Instant) -> bool {
            assert!(Instant::now() < cutoff);
            self.0.push(event);
            true
        }
        fn release(&mut self) -> bool {
            self.0
                .iter()
                .all(|e| matches!(e, InputEvent::Pointer { .. } | InputEvent::Paste(_)))
        }
    }
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let mut win = End::new(host.clipboard(BOTH).unwrap(), "old");
    let mut mac = End::new(client.clipboard(BOTH).unwrap(), "other");
    let mut desktop = Desktop::default();
    let pointer = InputEvent::Pointer { x: 5, y: 17 };
    let mut stamped = None;
    let (result, ()) = tokio::join!(
        host.run_desktop(std::future::pending(), || {}, &mut desktop),
        async {
            exchange(&mut mac, &mut win).await;
            assert_eq!(client.lease_id(), None);
            mac.board
                .copy(Some(&"x".repeat(MAX_CLIPBOARD_TEXT_BYTES as usize)));
            mac.tick();
            assert!(!mac.sync.paste_ready());
            // Deliberately don't service the receiving clipboard, as if Win32
            // were blocked on a provider. The ordered input lane must still run.
            timeout(Duration::from_millis(200), async {
                client.enter_focus().await.unwrap();
                assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
                let lease = client.lease_id().unwrap();
                let scope = client.input_scope().unwrap();
                client.send_input(&scope, pointer, || true).await.unwrap();
                client.heartbeat().await.unwrap();
                assert_eq!(
                    client.receive().await.unwrap(),
                    ClientUpdate::InputReceipt(InputReceipt::Renewed(lease))
                );
                client.leave_focus().await.unwrap();
                assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
            })
            .await
            .unwrap();
            assert!(!mac.sync.paste_ready());
            exchange(&mut mac, &mut win).await;
            assert_eq!(win.board.writes, 1);
            assert_eq!(mac.sync.stats().sent, 1);
            assert_eq!(client.lease_id(), None);
            let paste = InputEvent::Paste(mac.sync.paste().unwrap().unwrap());
            stamped = Some(paste);
            client.enter_focus().await.unwrap();
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
            let scope = client.input_scope().unwrap();
            client.send_input(&scope, paste, || true).await.unwrap();
            client.leave_focus().await.unwrap();
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
            client.disconnect_view().await.unwrap();
        }
    );
    result.unwrap();
    assert_eq!(desktop.0, [pointer, stamped.unwrap()]);
    drop((mac, win));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn one_way_never_reads_the_destination_and_recovers_after_a_counter_race() {
    for direction in ["to-mac", "to-windows"] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, client) = lab.pair().await.unwrap();
        let mut a = End::new(host.clipboard(BOTH).unwrap(), "old");
        let mut b = End::new(
            client
                .clipboard(Directions::parse(direction, false).unwrap())
                .unwrap(),
            "other",
        );
        if direction == "to-windows" {
            std::mem::swap(&mut a, &mut b);
        }
        exchange(&mut a, &mut b).await;
        b.board.race = true;
        a.board.copy(Some("older"));
        exchange(&mut a, &mut b).await;
        assert_eq!(b.board.value.as_deref(), Some("newer local"));
        assert_eq!(a.sync.stats().rejected, 1);
        assert!(!a.sync.paste_ready());
        a.board.copy(Some("newest"));
        exchange(&mut a, &mut b).await;
        assert_eq!(b.board.value.as_deref(), Some("newest"));
        assert_eq!((b.board.reads, a.board.writes, b.board.writes), (0, 0, 1));
        drop((a, b, host, client));
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn unavailable_or_unsupported_text_never_pastes_an_old_value_or_wedges_the_pair() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut win = End::new(host.clipboard(BOTH).unwrap(), "old");
    let mut mac = End::new(client.clipboard(BOTH).unwrap(), "other");
    exchange(&mut mac, &mut win).await;
    mac.board.unstable = true;
    mac.board.copy(Some("delayed"));
    mac.tick();
    assert!(!mac.sync.paste_ready());
    mac.board.unstable = false;
    let big = "x".repeat(MAX_CLIPBOARD_TEXT_BYTES as usize + 1);
    for invalid in [None, Some(big.as_str()), Some("a\0b")] {
        mac.board.copy(invalid);
        exchange(&mut mac, &mut win).await;
        assert!(!mac.sync.paste_ready());
        assert_eq!(win.board.writes, 0);
    }
    mac.board.copy(Some("simultaneous A"));
    win.board.copy(Some("simultaneous B"));
    exchange(&mut mac, &mut win).await;
    assert_eq!((win.board.writes, mac.board.writes), (0, 0));
    win.board.copy(Some("new copy"));
    exchange(&mut mac, &mut win).await;
    assert_eq!(mac.board.value.as_deref(), Some("new copy"));
    assert!(mac.sync.paste_ready());
    drop((mac, win, host, client));
    lab.shutdown().await.unwrap();
}

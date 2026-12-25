using Union;

static void Expect(bool ok, string issue)
{
    if (!ok) throw new InvalidOperationException(issue);
}

var saved = new Snapshot("idle", "", "192.168.1.2", new string('a', 64), "192.168.1.1:54321",
    "h264", 24, 60, null, 8, "", true, null, null, false, false);
var off = SharingStatus.From(saved);
var waiting = SharingStatus.From(saved with { State = "ready" });
var connected = SharingStatus.From(saved with { State = "connected" });
var saving = SharingStatus.From(saved with { State = "saving" });
Expect(off.Title == "Sharing is off" && off.CanEdit && !off.CanStop, "Idle allowed stop or hid setup");
Expect(waiting.Title == "Waiting for Mac" && waiting.CanStop && !waiting.CanEdit, "Waiting did not expose stop");
Expect(connected.Title == "Sharing with Mac" && connected.Glyph != waiting.Glyph && connected.CanStop && !connected.CanEdit,
    "Connected and listening were not distinguishable");
Expect(saving.CanStop && !saving.CanEdit, "Report saving must still allow stop");
var retry = SharingStatus.From(saved with { State = "retry", Remaining = null });
Expect(retry.CanStop && !retry.CanEdit && retry.Title != waiting.Title, "Retry hid Stop or appeared connected");
Expect(SharingStatus.From(saved with { State = "starting" }).CanStop, "Stop unavailable during startup");
var stopping = SharingStatus.From(saved with { State = "stopping" });
Expect(!stopping.CanStop && !stopping.CanEdit && stopping.Title == "Stopping sharing…", "Unsafe action during stop");
var stopPending = true;
foreach (var phase in new[] { "ready", "connected", "stopping", "saving", "retry" })
{
    stopPending = SharingStatus.StopPending(saved with { State = phase }, stopPending);
    Expect(stopPending, $"Stop was cleared before controller shutdown: {phase}");
}
Expect(!SharingStatus.StopPending(saved, stopPending), "Confirmed shutdown left Stop pending");
Expect(SharingStatus.Unavailable(true).WindowTitle == "Union — Host shutdown not confirmed", "Tray would hide unconfirmed shutdown");
foreach (var phase in new[] { "review", "import" })
{
    var pending = SharingStatus.From(saved with { State = phase });
    Expect(!pending.CanEdit && !pending.CanStop && pending.Title.EndsWith("Sharing is off"), $"Review implied active sharing: {phase}");
}

var peer = SavedPeer.Empty.Update(saved);
Expect(peer.Verified && peer.Fingerprint == saved.Pin && peer.Reports == "Local only", "Restored peer identity or local report scope lost");
var candidate = saved with { State = "import", Mac = "192.168.1.3", Pin = new string('b', 64), Reports = "chosen folder" };
Expect(peer.Update(candidate).Fingerprint == saved.Pin && !SavedPeer.Empty.Update(candidate).HasFiles, "Unconfirmed import appeared saved");
var accepted = peer.Update(candidate with { State = "idle" });
Expect(accepted.Fingerprint == candidate.Pin && accepted.Reports == candidate.Reports, "Accepted identity or report destination lost");
var removed = accepted.Update(saved with { Mac = "", Pin = "", Saved = false });
Expect(!removed.HasFiles && !removed.Verified && removed.Fingerprint == "", "Forget left a visible peer or action");
var incomplete = accepted.Update(saved with { Mac = "", Pin = "" });
Expect(incomplete.HasFiles && !incomplete.Verified && incomplete.Forget == "Clear saved files", "Partial cleanup hid retry or retained a verified peer");

const int icon = 1 << 16;
Expect(Tray.IsActivation(true, 1, 0x92345870, icon | 0x401), "Keyboard activation failed with packed coordinates");
Expect(Tray.IsActivation(true, 1, 0, icon | 0x202) && Tray.IsActivation(true, 1, 0, icon | 0x7B), "Mouse or context activation failed");
Expect(!Tray.IsActivation(true, 1, 1, 2 * icon | 0x401) && !Tray.IsActivation(true, 1, 1, icon | 0x200), "Foreign icon or hover activated Union");
Expect(Tray.IsActivation(false, 1, 1, 0x205) && !Tray.IsActivation(false, 1, 2, 0x202), "Legacy callback fallback lost its icon check");

Console.WriteLine("Union offline Windows launcher checks passed");

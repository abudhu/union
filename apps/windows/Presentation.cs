namespace Union;

// A projection of controller snapshots, not a second sharing state machine.
internal readonly record struct SharingStatus(string Title, string Glyph, string Scope, string Action,
    bool CanEdit = false, bool CanStop = false)
{
    internal string WindowTitle => $"Union — {Title}";
    internal static SharingStatus Stopping => new("Stopping sharing…", "\uE71A", "Waiting for shutdown confirmation", "Stopping…");

    // Once Stop is sent, the controller can still publish a queued active
    // snapshot or save diagnostics. Only an idle snapshot confirms shutdown.
    internal static bool StopPending(Snapshot report, bool requested) => requested && report.State != "idle";

    internal static SharingStatus From(Snapshot? report) => report?.State switch
    {
        "stopping" => Stopping,
        "starting" => Active("Starting sharing…", "\uE823", "Preparing to listen"),
        "ready" => Active("Waiting for Mac", "\uE823", "Sharing is approved; no Mac connected"),
        "connected" => Active("Sharing with Mac", "\uE8FB", "The Mac can control this desktop"),
        "saving" => Active("Saving report…", "\uE74E", "Stop sharing to prevent another connection"),
        "retry" => Active("Preparing to reconnect…", "\uE823", "No Mac connected; waiting to listen again"),
        "import" => new("Confirm Mac · Sharing is off", "\uE946", "Verify the fingerprint before saving", "Review sharing"),
        "review" => new("Review sharing · Sharing is off", "\uE946", "Nothing is shared until approved", "Review sharing"),
        "idle" => new("Sharing is off", "\uE711", "This display, keyboard and mouse", "Review sharing", CanEdit: true),
        _ => new("Opening Union…", "\uE823", "Waiting for the desktop controller", "Review sharing")
    };

    private static SharingStatus Active(string title, string glyph, string scope) =>
        new(title, glyph, scope, "Stop sharing", CanStop: true);

    internal static SharingStatus Unavailable(bool shutdownUnconfirmed) => shutdownUnconfirmed
        ? new("Host shutdown not confirmed", "\uE7BA", "Controller unavailable", "Unavailable")
        : new("Controller unavailable", "\uE7BA", "Sharing controls unavailable", "Unavailable");
}

internal readonly record struct SavedPeer(bool HasFiles, bool Verified, string Title, string Address,
    string Fingerprint, string Reports, string Import, string Forget)
{
    internal static SavedPeer Empty => new(false, false, "No Mac saved", "Choose a profile to pair with a Mac.",
        "", "Local only", "Choose profile", "Forget this Mac");

    internal SavedPeer Update(Snapshot report) => report.State == "import" ? this : report.Mac.Length > 0
        ? new(true, true, $"Saved Mac · {report.Mac}", $"This PC: {report.Bind}", report.Pin,
              report.Reports.Length == 0 ? "Local only" : report.Reports, "Change profile", "Forget this Mac")
        : report.Saved
            ? new(true, false, "Saved files need attention", "No verified Mac. Clear the saved files or choose a profile.",
                  "No verified Mac", "Local only", "Choose profile", "Clear saved files")
            : Empty;
}

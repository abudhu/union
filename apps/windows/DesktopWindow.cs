using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation.Peers;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Markup;
using Microsoft.UI.Xaml.Media;
using Microsoft.Windows.Storage.Pickers;
using Windows.Graphics;
using System.Runtime.InteropServices;

namespace Union;

internal sealed partial class DesktopWindow : Window
{
    private readonly Controller controller = new();
    private readonly Tray tray;
    private readonly Grid root;
    private readonly Button import, forget, action;
    private readonly ComboBox codec, bitrate, frames, availability;
    private readonly CheckBox clipboardToMac, clipboardToWindows, filesToMac, filesToWindows, imagesToMac, imagesToWindows;
    private readonly ToggleSwitch playbackAudio, administrator;
    private readonly Expander details, video;
    private Snapshot? current;
    private SavedPeer peer = SavedPeer.Empty;
    private bool waiting, stopRequested, closed;
    private ContentDialog? dialog;
    private static readonly int[] Rates = [12, 16, 24];

    internal DesktopWindow()
    {
        Title = "Union";
        SystemBackdrop = new MicaBackdrop();
        var icon = Path.Combine(AppContext.BaseDirectory, "Union.ico");
        AppWindow.SetIcon(icon);
        using var layout = new StreamReader(typeof(App).Assembly.GetManifestResourceStream("Union.Desktop.xaml")!);
        root = (Grid)XamlReader.Load(layout.ReadToEnd());
        Content = root;
        import = Find<Button>("Import");
        forget = Find<Button>("Forget");
        action = Find<Button>("Action");
        details = Find<Expander>("Details");
        administrator = Find<ToggleSwitch>("Administrator");
        clipboardToMac = Find<CheckBox>("ClipboardToMac");
        clipboardToWindows = Find<CheckBox>("ClipboardToWindows");
        filesToMac = Find<CheckBox>("FilesToMac");
        filesToWindows = Find<CheckBox>("FilesToWindows");
        imagesToMac = Find<CheckBox>("ImagesToMac");
        imagesToWindows = Find<CheckBox>("ImagesToWindows");
        playbackAudio = Find<ToggleSwitch>("PlaybackAudio");
        availability = Find<ComboBox>("Availability");
        video = Find<Expander>("Video");
        // Expanding fires before the new controls contribute to the scroll extent.
        foreach (var section in new[] { details, video })
        {
            section.SizeChanged += (_, e) =>
            {
                if (section.IsExpanded && e.NewSize.Height > e.PreviousSize.Height)
                    section.StartBringIntoView();
            };
            section.AccessKeyInvoked += (_, e) =>
            {
                if (!section.IsEnabled) return;
                section.IsExpanded = !section.IsExpanded;
                e.Handled = true;
            };
        }
        codec = Find<ComboBox>("Codec");
        bitrate = Find<ComboBox>("Rate");
        frames = Find<ComboBox>("Fps");
        foreach (var box in new[] { codec, bitrate, frames })
            box.SelectionChanged += (_, _) => ShowQuality();
        import.Click += async (_, _) => await ChooseProfile();
        forget.Click += async (_, _) =>
        {
            var before = current;
            if (before?.State != "idle" || waiting || !peer.HasFiles) return;
            var (title, accept) = peer.Verified ? ("Forget this Mac?", "Forget") : ("Clear saved files?", "Clear files");
            if (await Confirm(title, "Remove the saved connection, cached public certificate and video preferences on this PC. Original certificates and reports stay in place.", accept)
                && ReferenceEquals(current, before))
                await Send(new { op = "forget" });
        };
        action.Click += async (_, _) =>
        {
            if (!action.IsEnabled) return;
            if (current?.State == "idle")
                await Send(new { op = "review", codec = codec.SelectedIndex == 0 ? "h264" : "hevc",
                    mbps = Rates[bitrate.SelectedIndex], fps = frames.SelectedIndex == 0 ? 30 : 60,
                    clipboard = Direction(clipboardToMac, clipboardToWindows), files = Direction(filesToMac, filesToWindows),
                    images = Direction(imagesToMac, imagesToWindows), playback_audio = playbackAudio.IsOn,
                    administrator = administrator.IsOn, while_open = availability.SelectedIndex == 1 });
            else await Send(new { op = "stop" }, stop: true);
        };
        var hwnd = WinRT.Interop.WindowNative.GetWindowHandle(this);
        tray = new Tray(hwnd, icon, () =>
        {
            if (AppWindow.Presenter is OverlappedPresenter { State: OverlappedPresenterState.Minimized } p) p.Restore();
            Activate();
        });
        var work = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Nearest).WorkArea;
        var scale = Tray.GetDpiForWindow(hwnd) / 96d;
        var width = Math.Min(work.Width, (int)(544 * scale));
        var height = Math.Min(work.Height, (int)(780 * scale));
        AppWindow.MoveAndResize(new RectInt32(work.X + (work.Width - width) / 2, work.Y + (work.Height - height) / 2, width, height));
        Closed += (_, _) =>
        {
            closed = true;
            controller.Dispose();
            tray.Dispose();
        };
        DisplayStatus(SharingStatus.From(null));
        root.Loaded += Loaded;
    }

    private void Loaded(object sender, RoutedEventArgs args)
    {
        root.Loaded -= Loaded;
        _ = controller.Run(Render, Lost);
    }

    private T Find<T>(string name) => (T)root.FindName(name);
    private void Label(string name, string text) => Find<TextBlock>(name).Text = text;

    private void ShowQuality()
    {
        if (codec.SelectedIndex < 0 || bitrate.SelectedIndex < 0 || frames.SelectedIndex < 0) return;
        Label("Summary", $"{(codec.SelectedIndex == 0 ? "H.264" : "HEVC")}  ·  {Rates[bitrate.SelectedIndex]} Mbps  ·  {(frames.SelectedIndex == 0 ? 30 : 60)} fps");
    }

    private async Task ChooseProfile()
    {
        if (waiting || current?.State != "idle") return;
        waiting = true;
        EnableActions(SharingStatus.From(current));
        string? path = null;
        try
        {
            var picker = new FileOpenPicker(AppWindow.Id) { CommitButtonText = "Choose profile" };
            picker.FileTypeFilter.Add(".json");
            path = (await picker.PickSingleFileAsync())?.Path;
        }
        catch (COMException) { if (!closed) Label("DetailText", "Could not open the file picker."); }
        waiting = false;
        if (closed || current?.State != "idle") return;
        if (path != null) await Send(new { op = "import", path });
        else EnableActions(SharingStatus.From(current));
    }

    private async Task<bool> Confirm(string title, string text, string accept)
    {
        var confirmation = new ContentDialog
        {
            Title = title, PrimaryButtonText = accept, CloseButtonText = "Cancel",
            XamlRoot = root.XamlRoot, DefaultButton = ContentDialogButton.Close,
            Content = new TextBlock { Text = text, TextWrapping = TextWrapping.Wrap, IsTextSelectionEnabled = true }
        };
        dialog = confirmation;
        try { return await confirmation.ShowAsync() == ContentDialogResult.Primary; }
        catch (COMException) { return false; }
        finally { dialog = null; }
    }

    private async Task Review(Snapshot snapshot)
    {
        bool pairing = snapshot.State == "import";
        bool approved = pairing
            ? await Confirm("Save this Mac?", snapshot.Message, "Save Mac")
            : await Confirm("Share this desktop?", snapshot.Message, "Start sharing");
        if (ReferenceEquals(current, snapshot) && !closed)
            await Send(new { op = approved ? (pairing ? "accept" : "start") : "cancel" });
    }

    private async Task Send(object command, bool stop = false)
    {
        if (closed || current == null || waiting) return;
        waiting = true;
        stopRequested = stop;
        DisplayStatus(stop ? SharingStatus.Stopping : SharingStatus.From(current));
        if (!await controller.Send(command) && !closed && current != null)
            Lost("Could not send the request. Close Union and reopen it.");
    }

    private void EnableActions(SharingStatus status)
    {
        bool editable = !waiting && status.CanEdit;
        import.IsEnabled = editable;
        forget.IsEnabled = editable && peer.HasFiles;
        bool canShare = editable && peer.Verified;
        clipboardToMac.IsEnabled = clipboardToWindows.IsEnabled = filesToMac.IsEnabled = filesToWindows.IsEnabled =
            imagesToMac.IsEnabled = imagesToWindows.IsEnabled = playbackAudio.IsEnabled =
            administrator.IsEnabled = video.IsEnabled = availability.IsEnabled = canShare;
        action.IsEnabled = !waiting && (status.CanStop || editable && peer.Verified);
    }

    private void DisplayStatus(SharingStatus status)
    {
        var headline = Find<TextBlock>("Status");
        if (headline.Text != status.Title)
        {
            headline.Text = status.Title;
            if (AutomationPeer.ListenerExists(AutomationEvents.LiveRegionChanged))
                FrameworkElementAutomationPeer.CreatePeerForElement(headline)?.RaiseAutomationEvent(AutomationEvents.LiveRegionChanged);
        }
        Title = status.WindowTitle;
        tray.Update(Title);
        Find<FontIcon>("StatusIcon").Glyph = status.Glyph;
        var scope = current?.Remaining is int count ? $"{status.Scope}. Sessions left: {count}."
            : $"{status.Scope}. Available while Union is open.";
        Label("Scope", status.CanStop ? scope : status.Scope);
        action.Content = status.Action;
        EnableActions(status);
    }

    private void Lost(string message)
    {
        bool mayBeSharing = current?.State is "starting" or "ready" or "connected" or "saving" or "retry" or "stopping"
            || (waiting && current?.State == "review");
        current = null;
        stopRequested = false;
        dialog?.Hide();
        controller.Dispose();
        DisplayStatus(SharingStatus.Unavailable(mayBeSharing));
        details.IsExpanded = video.IsExpanded = playbackAudio.IsOn = administrator.IsOn = false;
        details.Visibility = forget.Visibility = Visibility.Collapsed;
        foreach (var card in new[] { "ClipboardCard", "FilesCard", "ImagesCard", "PlaybackAudioCard", "AdministratorCard" })
            Find<Border>(card).Visibility = Visibility.Collapsed;
        Label("Peer", "Connection unavailable");
        Label("Address", "");
        Label("Pin", "");
        Label("Reports", "");
        import.Content = "Choose profile";
        Label("DetailText", mayBeSharing
            ? "Check Task Manager for union-host.exe and check the keyboard and mouse before reopening Union."
            : message);
        Find<ScrollViewer>("Page").ChangeView(null, 0, null, true);
    }

    private static string? Direction(CheckBox toMac, CheckBox toWindows) =>
        (toMac.IsChecked == true, toWindows.IsChecked == true) switch
        { (true, true) => "both", (true, false) => "to-mac", (false, true) => "to-windows", _ => null };

    private static void ShowDirection(string? direction, CheckBox toMac, CheckBox toWindows)
    {
        toMac.IsChecked = direction is "to-mac" or "both";
        toWindows.IsChecked = direction is "to-windows" or "both";
    }

    private void Render(Snapshot snapshot)
    {
        if (snapshot.State == "fatal") { Lost(snapshot.Message); return; }
        current = snapshot;
        stopRequested = SharingStatus.StopPending(snapshot, stopRequested);
        waiting = stopRequested;
        peer = peer.Update(snapshot);
        bool reviewing = snapshot.State is "import" or "review";
        Label("DetailText", reviewing ? "Confirm or cancel in the dialog." : snapshot.Message);
        Label("Peer", peer.Title);
        Label("Address", peer.Address);
        Label("Pin", peer.Fingerprint);
        Label("Reports", peer.Reports);
        details.Visibility = forget.Visibility = peer.HasFiles ? Visibility.Visible : Visibility.Collapsed;
        if (!peer.HasFiles) details.IsExpanded = false;
        forget.Content = peer.Forget;
        import.Content = peer.Import;
        ShowDirection(snapshot.Clipboard, clipboardToMac, clipboardToWindows);
        ShowDirection(snapshot.Files, filesToMac, filesToWindows);
        ShowDirection(snapshot.Images, imagesToMac, imagesToWindows);
        playbackAudio.IsOn = snapshot.PlaybackAudio;
        administrator.IsOn = snapshot.Administrator;
        if (snapshot.State == "idle") availability.SelectedIndex = 0;
        codec.SelectedIndex = snapshot.Codec == "hevc" ? 1 : 0;
        bitrate.SelectedIndex = Array.IndexOf(Rates, snapshot.Mbps);
        frames.SelectedIndex = snapshot.Fps == 30 ? 0 : 1;
        DisplayStatus(stopRequested ? SharingStatus.Stopping : SharingStatus.From(snapshot));
        if (reviewing) _ = Review(snapshot);
    }
}

using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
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
    private readonly ComboBox codec, bitrate, frames;
    private readonly ToggleSwitch clipboard;
    private readonly CheckBox filesToMac, filesToWindows;
    private readonly Expander details, video;
    private Snapshot? current;
    private bool waiting, closed;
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
        clipboard = Find<ToggleSwitch>("Clipboard");
        filesToMac = Find<CheckBox>("FilesToMac");
        filesToWindows = Find<CheckBox>("FilesToWindows");
        video = Find<Expander>("Video");
        // Expanding fires before the new controls contribute to the scroll extent.
        foreach (var section in new[] { details, video })
            section.SizeChanged += (_, e) =>
            {
                if (section.IsExpanded && e.NewSize.Height > e.PreviousSize.Height)
                    section.StartBringIntoView();
            };
        codec = Find<ComboBox>("Codec");
        bitrate = Find<ComboBox>("Rate");
        frames = Find<ComboBox>("Fps");
        foreach (var box in new[] { codec, bitrate, frames })
            box.SelectionChanged += (_, _) => ShowQuality();
        import.Click += async (_, _) => await ChooseProfile();
        forget.Click += async (_, _) =>
        {
            if (await Confirm("Forget this Mac?", "Remove the saved connection, cached public certificate and video preferences on this PC. Original certificates and reports stay in place.", "Forget"))
                await Send(new { op = "forget" });
        };
        action.Click += async (_, _) =>
        {
            if (current?.State == "idle")
                await Send(new { op = "review", codec = codec.SelectedIndex == 0 ? "h264" : "hevc",
                    mbps = Rates[bitrate.SelectedIndex], fps = frames.SelectedIndex == 0 ? 30 : 60, clipboard = clipboard.IsOn,
                    files = (filesToMac.IsChecked == true, filesToWindows.IsChecked == true) switch
                    { (true, true) => "both", (true, false) => "to-mac", (false, true) => "to-windows", _ => (string?)null } });
            else await Send(new { op = "stop" });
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
        var height = Math.Min(work.Height, (int)(636 * scale));
        AppWindow.MoveAndResize(new RectInt32(work.X + (work.Width - width) / 2, work.Y + (work.Height - height) / 2, width, height));
        Closed += (_, _) =>
        {
            closed = true;
            controller.Dispose();
            tray.Dispose();
        };
        EnableActions();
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
        EnableActions();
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
        else EnableActions();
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

    private async Task Send(object command)
    {
        if (closed || current == null || waiting) return;
        waiting = true;
        EnableActions();
        if (!await controller.Send(command) && !closed && current != null)
            Lost("Could not send the request. Close Union and reopen it.");
    }

    private void EnableActions()
    {
        bool idle = !waiting && current?.State == "idle";
        import.IsEnabled = forget.IsEnabled = clipboard.IsEnabled = filesToMac.IsEnabled = filesToWindows.IsEnabled = video.IsEnabled = idle;
        action.IsEnabled = idle && current!.Mac.Length > 0 || !waiting && current?.State is "ready" or "starting" or "connected" or "saving";
    }

    private void Lost(string message)
    {
        bool mayBeSharing = current?.State is "starting" or "ready" or "connected" or "saving" or "stopping"
            || (waiting && current?.State == "review");
        current = null;
        dialog?.Hide();
        controller.Dispose();
        EnableActions();
        details.IsExpanded = video.IsExpanded = clipboard.IsOn = false;
        details.Visibility = Visibility.Collapsed;
        Find<Border>("ClipboardCard").Visibility = Visibility.Collapsed;
        Find<Border>("FilesCard").Visibility = Visibility.Collapsed;
        Label("Peer", "Connection unavailable");
        Label("Address", "");
        Label("Pin", "");
        Label("Reports", "");
        Label("Scope", mayBeSharing ? "Host shutdown not confirmed" : "Controller unavailable");
        import.Content = "Choose profile";
        action.Content = "Unavailable";
        Label("Status", "Controller unavailable");
        Label("DetailText", mayBeSharing
            ? "Check Task Manager for union-host.exe and check the keyboard and mouse before reopening Union."
            : message);
        Find<ScrollViewer>("Page").ChangeView(null, 0, null, true);
        tray.Update("Controller unavailable");
    }

    private void Render(Snapshot snapshot)
    {
        if (snapshot.State == "fatal") { Lost(snapshot.Message); return; }
        current = snapshot;
        waiting = false;
        var idle = snapshot.State == "idle";
        var paired = snapshot.Mac.Length > 0;
        var status = snapshot.State switch
        {
            "import" => "Confirm Mac", "review" => "Review sharing", "starting" => "Starting…", "ready" => "Waiting for Mac",
            "connected" => "Sharing with Mac", "saving" => "Saving report…", "stopping" => "Stopping…",
            _ => "Sharing is off"
        };
        Label("Status", status);
        tray.Update(status);
        bool reviewing = snapshot.State is "import" or "review";
        Label("DetailText", reviewing ? "Sharing is off." : snapshot.Message);
        Label("Peer", paired ? $"Mac  ·  {snapshot.Mac}" : "Connect a Mac");
        Label("Address", paired ? $"This PC: {snapshot.Bind}" : "Use the Mac certificate in Downloads.");
        Label("Pin", paired ? snapshot.Pin : "No verified Mac. Clear the saved files or import a profile.");
        Label("Reports", snapshot.Reports.Length == 0 ? "Local only" : snapshot.Reports);
        Label("Scope", idle || reviewing ? "This display, keyboard and mouse" : $"{snapshot.Remaining} sessions including this one");
        details.Visibility = snapshot.Saved ? Visibility.Visible : Visibility.Collapsed;
        if (!snapshot.Saved) details.IsExpanded = false;
        forget.Content = paired ? "Forget this Mac" : "Clear saved files";
        import.Content = paired ? "Change" : "Choose profile";
        action.Content = idle || reviewing ? "Review sharing" : "Stop sharing";
        clipboard.IsOn = snapshot.Clipboard;
        filesToMac.IsChecked = snapshot.Files is "to-mac" or "both";
        filesToWindows.IsChecked = snapshot.Files is "to-windows" or "both";
        codec.SelectedIndex = snapshot.Codec == "hevc" ? 1 : 0;
        bitrate.SelectedIndex = Array.IndexOf(Rates, snapshot.Mbps);
        frames.SelectedIndex = snapshot.Fps == 30 ? 0 : 1;
        EnableActions();
        if (reviewing) _ = Review(snapshot);
    }
}

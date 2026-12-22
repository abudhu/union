using System.Runtime.InteropServices;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Markup;
using Microsoft.UI.Xaml.XamlTypeInfo;

namespace Union;

internal static class Program
{
    [DllImport("user32.dll", ExactSpelling = true, CharSet = CharSet.Unicode)]
    internal static extern int MessageBoxW(nint hwnd, string message, string title, uint style);

    [STAThread]
    private static int Main(string[] args)
    {
        if (args.Length != 0) return 2;
        // Load the app-local Windows App Runtime before creating any WinUI object.
        Microsoft.Windows.Foundation.UndockedRegFreeWinRTCS.AutoInitialize.AccessWindowsAppSDK();
        WinRT.ComWrappersSupport.InitializeComWrappers();
        Application.Start(initialized =>
        {
            SynchronizationContext.SetSynchronizationContext(
                new DispatcherQueueSynchronizationContext(DispatcherQueue.GetForCurrentThread()));
            _ = new App();
        });
        return Environment.ExitCode;
    }

}

internal sealed partial class App : Application, IXamlMetadataProvider
{
    private XamlControlsXamlMetaDataProvider? provider;
    private XamlControlsXamlMetaDataProvider Types => provider ??= new();
    private DesktopWindow? window;

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
        try
        {
            Resources.MergedDictionaries.Add(new XamlControlsResources());
            window = new DesktopWindow();
            window.Activate();
        }
        catch (Exception error) when (error is COMException or InvalidOperationException or IOException or XamlParseException or TypeLoadException)
        {
            Program.MessageBoxW(0, $"Union couldn't open its window.\n{error.GetType().Name} (0x{error.HResult:X8})\n{error.Message}", "Union", 0x10);
            Environment.ExitCode = 1;
            Exit();
        }
    }

    public IXamlType GetXamlType(Type type) => Types.GetXamlType(type);
    public IXamlType GetXamlType(string fullName) => Types.GetXamlType(fullName);
    public XmlnsDefinition[] GetXmlnsDefinitions() => Types.GetXmlnsDefinitions();
}

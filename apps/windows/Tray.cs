using System.Runtime.InteropServices;

namespace Union;

// Subclass the WinUI HWND only on its owning thread. Tray clicks restore the
// window, never authorize sharing. Minimize and close remain ordinary actions.
internal sealed class Tray : IDisposable
{
    private const uint Callback = 0x8001;
    private const uint Add = 0, Modify = 1, Delete = 2, SetVersion = 4, Version4 = 4;
    private const uint NotifyMessage = 1, NotifyIconHandle = 2, NotifyTip = 4, ShowTip = 0x80;
    private const uint LeftButtonUp = 0x202, RightButtonUp = 0x205, ContextMenu = 0x7B;
    private const uint Select = 0x400, KeySelect = 0x401;
    private readonly uint taskbarCreated = RegisterWindowMessageW("TaskbarCreated");
    private readonly SubclassProc proc;
    private readonly Action restore;
    private NotifyIcon icon;
    private bool added, version4, subclassed;

    internal Tray(nint hwnd, string path, Action restore)
    {
        this.restore = restore;
        proc = OnMessage;
        int size = GetSystemMetricsForDpi(49, GetDpiForWindow(hwnd));
        icon = new NotifyIcon
        {
            Size = (uint)Marshal.SizeOf<NotifyIcon>(), Window = hwnd, Id = 1,
            Flags = NotifyMessage | NotifyIconHandle | NotifyTip | ShowTip,
            Message = Callback, Icon = LoadImageW(0, path, 1, size, size, 0x10),
            Tip = "Union", Info = "", Title = "", Version = Version4
        };
        subclassed = icon.Icon != 0 && SetWindowSubclass(hwnd, proc, 1, 0);
        if (subclassed) RegisterIcon();
    }

    private void RegisterIcon()
    {
        added = Shell_NotifyIconW(Add, ref icon);
        version4 = added && Shell_NotifyIconW(SetVersion, ref icon);
    }

    internal void Update(string title)
    {
        if (icon.Tip == title) return;
        icon.Tip = title;
        if (added) Shell_NotifyIconW(Modify, ref icon);
    }

    private nint OnMessage(nint hwnd, uint message, nuint w, nint l, nuint id, nuint data)
    {
        try
        {
            if (message == Callback && IsActivation(version4, icon.Id, w, l))
            {
                restore();
                return 0;
            }
            if (taskbarCreated != 0 && message == taskbarCreated)
                RegisterIcon();
        }
        catch (COMException) { /* Window is closing. */ }
        return DefSubclassProc(hwnd, message, w, l);
    }

    internal static bool IsActivation(bool version4, uint id, nuint w, nint l)
    {
        var packed = (uint)l;
        return version4
            ? (packed >> 16) == id && (packed & 0xFFFF) is LeftButtonUp or Select or KeySelect or ContextMenu
            : w == id && packed is LeftButtonUp or RightButtonUp;
    }

    public void Dispose()
    {
        if (icon.Icon == 0) return;
        if (subclassed) RemoveWindowSubclass(icon.Window, proc, 1);
        if (added) Shell_NotifyIconW(Delete, ref icon);
        DestroyIcon(icon.Icon);
        icon.Icon = 0;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct NotifyIcon
    {
        public uint Size;
        public nint Window;
        public uint Id, Flags, Message;
        public nint Icon;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Tip;
        public uint State, StateMask;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string Info;
        public uint Version;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)] public string Title;
        public uint InfoFlags;
        public Guid Guid;
        public nint Balloon;
    }

    private delegate nint SubclassProc(nint hwnd, uint msg, nuint w, nint l, nuint id, nuint data);
    [DllImport("comctl32.dll")] private static extern bool SetWindowSubclass(nint hwnd, SubclassProc proc, nuint id, nuint data);
    [DllImport("comctl32.dll")] private static extern bool RemoveWindowSubclass(nint hwnd, SubclassProc proc, nuint id);
    [DllImport("comctl32.dll")] private static extern nint DefSubclassProc(nint hwnd, uint msg, nuint w, nint l);
    [DllImport("shell32.dll", ExactSpelling = true)] private static extern bool Shell_NotifyIconW(uint op, ref NotifyIcon data);
    [DllImport("user32.dll", ExactSpelling = true, CharSet = CharSet.Unicode)] private static extern uint RegisterWindowMessageW(string name);
    [DllImport("user32.dll", ExactSpelling = true, CharSet = CharSet.Unicode)] private static extern nint LoadImageW(nint module, string path, int type, int width, int height, uint flags);
    [DllImport("user32.dll")] private static extern bool DestroyIcon(nint icon);
    [DllImport("user32.dll")] internal static extern uint GetDpiForWindow(nint hwnd);
    [DllImport("user32.dll")] private static extern int GetSystemMetricsForDpi(int metric, uint dpi);
}

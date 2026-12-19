using System.ComponentModel;
using System.Runtime.InteropServices;

namespace SessionDeck.Daemon;

/// <summary>
/// Hears the end of the Windows session in a process with no console and no WPF: one hidden, zero-size top-level
/// window on a thread of its own. A GUI-subsystem process is sent <c>WM_QUERYENDSESSION</c>, not
/// <c>CTRL_SHUTDOWN_EVENT</c>, and only top-level windows get it (a message-only window does not), so this is the
/// smallest thing that does. The window is never shown, so the compositor never draws it.
/// </summary>
internal sealed class ShutdownFreeze : IDisposable
{
    const uint WM_DESTROY = 0x0002;
    const uint WM_CLOSE = 0x0010;
    const uint WM_QUERYENDSESSION = 0x0011;
    const uint WM_ENDSESSION = 0x0016;

    delegate IntPtr WndProcDelegate(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct WNDCLASSEXW
    {
        public uint cbSize;
        public uint style;
        public IntPtr lpfnWndProc;
        public int cbClsExtra;
        public int cbWndExtra;
        public IntPtr hInstance;
        public IntPtr hIcon;
        public IntPtr hCursor;
        public IntPtr hbrBackground;
        public string? lpszMenuName;
        public string lpszClassName;
        public IntPtr hIconSm;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct MSG
    {
        public IntPtr hwnd;
        public uint message;
        public IntPtr wParam;
        public IntPtr lParam;
        public uint time;
        public int ptX;
        public int ptY;
        public uint lPrivate;
    }

    [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern ushort RegisterClassExW(ref WNDCLASSEXW wc);

    [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool UnregisterClassW(string className, IntPtr instance);

    [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateWindowExW(uint exStyle, string className, string windowName, uint style, int x, int y, int width, int height,
        IntPtr parent, IntPtr menu, IntPtr instance, IntPtr param);

    [DllImport("user32.dll")]
    static extern IntPtr DefWindowProcW(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);

    [DllImport("user32.dll")]
    static extern int GetMessageW(out MSG msg, IntPtr hwnd, uint min, uint max);

    [DllImport("user32.dll")]
    static extern bool TranslateMessage(ref MSG msg);

    [DllImport("user32.dll")]
    static extern IntPtr DispatchMessageW(ref MSG msg);

    [DllImport("user32.dll", SetLastError = true)]
    static extern bool PostMessageW(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);

    [DllImport("user32.dll")]
    static extern bool DestroyWindow(IntPtr hwnd);

    [DllImport("user32.dll")]
    static extern void PostQuitMessage(int exitCode);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr GetModuleHandleW(string? name);

    readonly Action _freeze;
    readonly WndProcDelegate _wndProc;
    readonly string _className = "SessionDeckShutdownFreeze_" + Guid.NewGuid().ToString("N");
    readonly object _gate = new();
    Thread? _thread;
    IntPtr _hwnd;
    bool _disposed;

    /// <param name="freeze">Defaults to <see cref="DesktopStateService.FreezeForShutdown"/>; tests pass their own, since that one sets a static.</param>
    public ShutdownFreeze(Action? freeze = null)
    {
        _freeze = freeze ?? DesktopStateService.FreezeForShutdown;
        _wndProc = WndProc;
    }

    /// <summary>The hidden window, once <see cref="Start"/> has made it.</summary>
    public IntPtr Window { get { lock (_gate) return _hwnd; } }

    /// <summary>Make the window and start listening. Returns whether the window exists.</summary>
    public bool Start()
    {
        lock (_gate)
        {
            if (_disposed) return false;
            if (_thread != null) return _hwnd != IntPtr.Zero;
            using var ready = new ManualResetEventSlim();
            _thread = new Thread(() => Pump(ready)) { IsBackground = true, Name = "shutdown-freeze" };
            _thread.Start();
            ready.Wait(TimeSpan.FromSeconds(5));
            return _hwnd != IntPtr.Zero;
        }
    }

    void Pump(ManualResetEventSlim ready)
    {
        IntPtr instance = GetModuleHandleW(null);
        bool registered = false;
        try
        {
            var wc = new WNDCLASSEXW
            {
                cbSize = (uint)Marshal.SizeOf<WNDCLASSEXW>(),
                lpfnWndProc = Marshal.GetFunctionPointerForDelegate(_wndProc),
                hInstance = instance,
                lpszClassName = _className,
            };
            if (RegisterClassExW(ref wc) == 0) throw new Win32Exception(Marshal.GetLastWin32Error(), "RegisterClassExW");
            registered = true;
            IntPtr hwnd = CreateWindowExW(0, _className, "SessionDeck daemon", 0, 0, 0, 0, 0, IntPtr.Zero, IntPtr.Zero, instance, IntPtr.Zero);
            if (hwnd == IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateWindowExW");
            _hwnd = hwnd;
        }
        catch (Exception ex)
        {
            App.LogError(ex);
            if (registered) UnregisterClassW(_className, instance);
            ready.Set();
            return;
        }
        ready.Set();
        while (GetMessageW(out var msg, IntPtr.Zero, 0, 0) > 0)
        {
            TranslateMessage(ref msg);
            DispatchMessageW(ref msg);
        }
        UnregisterClassW(_className, instance);
    }

    IntPtr WndProc(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam)
    {
        switch (msg)
        {
            case WM_QUERYENDSESSION:
                Freeze();
                return 1;
            case WM_ENDSESSION:
                if (wParam != IntPtr.Zero) Freeze();
                return IntPtr.Zero;
            case WM_CLOSE:
                DestroyWindow(hwnd);
                return IntPtr.Zero;
            case WM_DESTROY:
                PostQuitMessage(0);
                return IntPtr.Zero;
        }
        return DefWindowProcW(hwnd, msg, wParam, lParam);
    }

    void Freeze()
    {
        try { _freeze(); }
        catch (Exception ex) { App.LogError(ex); }
    }

    public void Dispose()
    {
        Thread? thread;
        IntPtr hwnd;
        lock (_gate)
        {
            if (_disposed) return;
            _disposed = true;
            thread = _thread;
            hwnd = _hwnd;
            _hwnd = IntPtr.Zero;
        }
        if (hwnd != IntPtr.Zero) PostMessageW(hwnd, WM_CLOSE, IntPtr.Zero, IntPtr.Zero);
        thread?.Join(TimeSpan.FromSeconds(2));
    }
}

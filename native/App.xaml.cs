using System;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.UI.Xaml;

namespace AirSend;

public partial class App : Application
{
    private MainWindow? window;
#if PORTABLE_PREVIEW
    internal const string DisplayName = "AirSend Portable Preview";
    private FileStream? previewLock;
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int MessageBox(IntPtr hwnd, string message, string title, uint flags);
#else
    internal const string DisplayName = "AirSend";
#endif

    public App() => InitializeComponent();

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
#if PORTABLE_PREVIEW
        try
        {
            var directory = Path.Combine(AppContext.BaseDirectory, "data");
            Directory.CreateDirectory(directory);
            if ((File.GetAttributes(directory) & FileAttributes.ReparsePoint) != 0)
                throw new IOException("Redirected preview data directory");
            previewLock = new FileStream(Path.Combine(directory, "preview.lock"),
                FileMode.OpenOrCreate, FileAccess.ReadWrite, FileShare.None);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            MessageBox(IntPtr.Zero, "Extract the preview into a writable folder and close any other preview using that folder.", DisplayName, 0x10);
            Exit();
            return;
        }
#endif
        window = new MainWindow();
        window.Activate();
    }
}

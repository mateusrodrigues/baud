using System.Collections.ObjectModel;
using Baud.Core;
using Microsoft.UI.Xaml;

namespace Baud;

/// <summary>
/// The sessions of every server this computer has paired with.
/// </summary>
public sealed partial class MainWindow : Microsoft.UI.Xaml.Window
{
    public ObservableCollection<ServerView> Servers { get; } = [];

    public MainWindow()
    {
        InitializeComponent();
        AppWindow.Resize(new Windows.Graphics.SizeInt32(720, 560));
        Closed += (_, _) => Disconnect();
        Connect();
    }

    private void Connect()
    {
        try
        {
            foreach (var server in BaudCore.PairedServers())
            {
                Servers.Add(new ServerView(server.Name, DispatcherQueue));
            }
            if (Servers.Count == 0)
            {
                Say("This computer hasn't paired with a server yet.");
            }
        }
        catch (BaudException e)
        {
            Say(ServerView.Describe(e));
        }
    }

    private void Say(string notice)
    {
        Notice.Text = notice;
        Notice.Visibility = Visibility.Visible;
    }

    /// <summary>
    /// Lets each server hear that the app is gone, for as long as the core
    /// takes to say it: half a second at most.
    /// </summary>
    private void Disconnect()
    {
        var ending = Servers.Select(s => Task.Run(s.Dispose)).ToArray();
        Task.WaitAll(ending, TimeSpan.FromSeconds(1));
    }
}

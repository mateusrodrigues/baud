using System.ComponentModel;
using Baud.Core;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;

namespace Baud;

/// <summary>
/// A server as the window shows it, kept up to date by a connection of its
/// own.
/// </summary>
public sealed partial class ServerView : INotifyPropertyChanged, IDisposable
{
    private readonly ServerClient? client;

    public string Name { get; }

    /// <summary>How the connection is, in words.</summary>
    public string State { get; private set; } = "Connecting…";

    public Visibility CanRetry { get; private set; } = Visibility.Collapsed;

    /// <summary>Its sessions, as last heard.</summary>
    public IReadOnlyList<SessionView> Sessions { get; private set; } = Array.Empty<SessionView>();

    public event PropertyChangedEventHandler? PropertyChanged;

    public ServerView(string name, DispatcherQueue queue)
    {
        Name = name;
        var version = typeof(ServerView).Assembly.GetName().Version?.ToString(3) ?? "0";
        try
        {
            client = ServerClient.Connect(name, "baud-windows", version, new Listener(this, queue));
        }
        catch (BaudException e)
        {
            State = Describe(e);
        }
    }

    public void Retry() => client?.RetryNow();

    public void Dispose() => client?.Dispose();

    /// <summary>What went wrong, for the person.</summary>
    internal static string Describe(BaudException e) => e switch
    {
        BaudException.NotPaired n => $"This computer hasn't paired with a server called {n.name}.",
        BaudException.Store s => s.reason,
        _ => e.Message,
    };

    private void Show(ConnectionState state)
    {
        State = state switch
        {
            ConnectionState.Connecting => "Connecting…",
            ConnectionState.Connected => "Connected",
            ConnectionState.Reconnecting r => $"Reconnecting… ({r.Reason})",
            ConnectionState.Offline o => $"Offline: {o.Reason}",
            _ => "",
        };
        CanRetry = state is ConnectionState.Offline ? Visibility.Visible : Visibility.Collapsed;
        Changed(nameof(State));
        Changed(nameof(CanRetry));
    }

    private void Show(Session[] sessions)
    {
        Sessions = sessions.Select((s, at) => new SessionView(s, at)).ToArray();
        Changed(nameof(Sessions));
    }

    private void Changed(string property) =>
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(property));

    /// <summary>
    /// Passes what the core says, on its own thread, to the window's.
    /// </summary>
    private sealed class Listener(ServerView view, DispatcherQueue queue) : ServerListener
    {
        public void ConnectionChanged(ConnectionState state) =>
            queue.TryEnqueue(() => view.Show(state));

        public void SessionsChanged(Session[] sessions) =>
            queue.TryEnqueue(() => view.Show(sessions));
    }
}

/// <summary>A session in the window's list.</summary>
public sealed class SessionView
{
    /// <summary>Its label, else its number in the server's order.</summary>
    public string Name { get; }

    /// <summary>What its tabs are called.</summary>
    public string Tabs { get; }

    internal SessionView(Session session, int at)
    {
        Name = session.Label ?? $"Session {at + 1}";
        Tabs = string.Join(" · ", session.Windows.Select(TabName));
    }

    /// <summary>
    /// The label a person gave it, else what its focused pane is called.
    /// </summary>
    private static string TabName(Core.Window window)
    {
        var block = window.Blocks.FirstOrDefault(b => b.Id == window.Focused);
        string?[] names = [window.Label, block?.Title, block?.Label];
        return names.FirstOrDefault(n => !string.IsNullOrWhiteSpace(n)) ?? "Terminal";
    }
}

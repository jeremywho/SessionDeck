using SessionDeck.Host;

namespace SessionDeck.Daemon;

/// <summary>
/// Sessions lost to a reboot or a crash: saved in <c>active-sessions.json</c>, seen within the last week, and live
/// nowhere now. Both the WPF window (<c>App</c>) and the headless <c>--daemon</c> bring them back through here, so
/// the rules that keep a live session from being started twice are written once.
/// </summary>
internal static class OrphanRestore
{
    /// <summary>A week, not a day: a machine can sit wedged or powered off well past 24 hours.</summary>
    public static readonly TimeSpan Window = TimeSpan.FromDays(7);

    /// <summary>Set to <c>1</c> to keep the daemon from resuming anything at startup.</summary>
    public const string DisableVariable = "SD_NO_AUTO_RESUME";

    /// <summary>
    /// The saved sessions to resume: seen since <paramref name="nowMs"/> less <see cref="Window"/> and in
    /// neither <paramref name="liveIds"/> nor, for Codex, a thread some process holds open.
    /// </summary>
    internal static List<SavedSession> ComputeOrphaned(IReadOnlyList<SavedSession> saved, IReadOnlySet<string> liveIds, Func<string, bool> codexThreadLive, long nowMs)
    {
        long cutoff = nowMs - (long)Window.TotalMilliseconds;
        return saved
            .Where(s => s.Id.Length > 0 && s.LastSeen >= cutoff)
            .Where(s => !liveIds.Contains(s.Id))
            .Where(s => s.Provider != SessionProvider.Codex || !codexThreadLive(s.Id))
            .ToList();
    }

    /// <summary>Every session id something running answers for: the scan, what each running host owns, and what a pane fanned out to.</summary>
    internal static HashSet<string> LiveIds(IEnumerable<string> scanned, IEnumerable<string> hosted, IEnumerable<string> children)
    {
        var live = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (var id in scanned.Concat(hosted).Concat(children))
            if (id.Length > 0) live.Add(id);
        return live;
    }

    /// <summary><see cref="ComputeOrphaned(IReadOnlyList{SavedSession}, IReadOnlySet{string}, Func{string, bool}, long)"/> over the registry, the scan and the hosts on disk now.</summary>
    public static List<SavedSession> ComputeOrphaned()
    {
        var saved = SessionRegistry.Load();
        if (saved.Count == 0) return new();
        // Agy has no registry of its own: a conversation is live while a host of this app still runs it, which is the
        // case across every restart of the app itself and of the daemon.
        var running = RunningHosts();
        var live = LiveIds(SessionScanner.Scan().Select(s => s.SessionId), HostedConversations(running), ChildConversations(running));
        // Codex has no registry to scan, and the probe thread does not exist yet, so each saved thread is asked about alone.
        return ComputeOrphaned(saved, live, CodexScanner.IsThreadLive, DateTimeOffset.UtcNow.ToUnixTimeMilliseconds());
    }

    static List<HostRecord> RunningHosts() => HostManager.Discover().Where(h => !h.HasExited && HostManager.IsAlive(h)).ToList();

    /// <summary>Whether a running host already holds this conversation: asked again right before each spawn.</summary>
    public static bool HostedNow(string sessionId)
    {
        var running = RunningHosts();
        return LiveIds(Array.Empty<string>(), HostedConversations(running), ChildConversations(running)).Contains(sessionId);
    }

    /// <summary>Every conversation some running pane's agy fanned out to, as the hosts recorded them.</summary>
    internal static IEnumerable<string> ChildConversations(IEnumerable<HostRecord> running) =>
        running.SelectMany(h => h.ChildConversations ?? new List<string>()).Distinct(StringComparer.OrdinalIgnoreCase);

    /// <summary>
    /// The session each running host owns: what it was told, and, for an agy pane, also what agy's own log says its
    /// process opened. Both, not either: a host from before the fan-out fix may be holding a child agent's id at this
    /// instant, and restoring the pane's real conversation beside the live pane would run two agys on one conversation.
    /// </summary>
    internal static IEnumerable<string> HostedConversations(IEnumerable<HostRecord> running, IReadOnlyDictionary<int, (int Parent, string Name)>? processes = null)
    {
        foreach (var h in running)
        {
            if (h.SessionId.Length > 0) yield return h.SessionId;
            if (!string.Equals(h.Provider, "Agy", StringComparison.OrdinalIgnoreCase)) continue;
            processes ??= Native.BuildProcessTable();
            int agyPid = AgyScanner.AgyPidUnder(h.ChildPid, processes);
            if (agyPid == 0) continue;
            string id = AgyScanner.ConversationFor(agyPid);
            if (id.Length > 0 && !string.Equals(id, h.SessionId, StringComparison.OrdinalIgnoreCase)) yield return id;
        }
    }

    /// <summary>
    /// The launch that brings a saved session back in a deck host: resumed when it has a transcript, started fresh under
    /// its own id when nothing was ever said, as a chat when that is what it was, and on its wrapper or not at all.
    /// </summary>
    internal static StartPlan PlanResume(SavedSession s, Settings settings, string homeDir,
        Func<string, string, bool, string, bool>? hasTranscript = null, Func<string, string>? launcherFor = null)
    {
        hasTranscript ??= (id, cwd, chat, configDir) => SessionScanner.HasTranscript(id, cwd, chat, configDir);
        launcherFor ??= ClaudeProfiles.CommandFor;
        string cwd = string.IsNullOrWhiteSpace(s.Cwd) ? homeDir : s.Cwd;
        bool chat = s.Kind == ChatStream.Kind, translated = chat && s.Provider != SessionProvider.Claude;
        string cmd = s.Provider switch
        {
            _ when translated => HostManager.TranslatedChatCommand(s.Provider),
            SessionProvider.Codex => HostManager.ResumeCodexCommand(s.Id, settings.CodexFlags),
            SessionProvider.Agy => HostManager.ResumeAgyCommand(s.Id, HostManager.AgyDefaultFlags),
            _ => ClaudeCommand(s, settings, chat, hasTranscript(s.Id, cwd, chat, ClaudeProfiles.ConfigDirFor(s.Profile)), launcherFor),
        };
        // What a translated chat was set to is not saved with the session, only its model: a Codex chat asks or not as the
        // deck's Codex terminals do, and an ACP agent comes back in the mode it starts in.
        var restore = translated ? new HostManager.ChatRestore(s.Provider == SessionProvider.Codex ? HostManager.CodexChatMode(settings.CodexFlags) : "", "", s.Model) : null;
        return new StartPlan(s.Id, s.Provider.ToString(), cmd, cwd, s.Name, "", chat ? ChatStream.Kind : "", restore, s.Profile);
    }

    static string ClaudeCommand(SavedSession s, Settings settings, bool chat, bool hasTranscript, Func<string, string> launcherFor)
    {
        // A wrapper's session comes back on the wrapper or not at all: plain claude would be another account and model.
        if (ClaudeProfiles.IsWrapper(s.Profile))
            return HostManager.WrapperCommand(ClaudeProfiles.Require(s.Profile), s.Id, resume: hasTranscript, chat, s.Name);
        string flags = settings.ResumeFlags;
        if (chat) return hasTranscript ? HostManager.ResumeClaudeChatCommand(s.Id, flags) : HostManager.NewClaudeChatCommand(s.Id, s.Name, flags);
        string launcher = launcherFor(s.Profile);
        return hasTranscript ? HostManager.ResumeClaudeCommand(s.Id, flags, launcher) : HostManager.NewClaudeCommand(s.Id, s.Name, flags, launcher: launcher);
    }

    /// <summary>
    /// Start a host for each orphan, skipping any a running host has taken meanwhile (another deck resuming at the same
    /// moment). One that cannot be planned or started is logged and the rest still start. Returns the hosts started.
    /// </summary>
    internal static List<HostRecord> ResumeAll(IReadOnlyList<SavedSession> orphans, Func<SavedSession, StartPlan> plan, Func<StartPlan, HostRecord> spawn,
        Func<string, bool> hostedNow, Action<string> log, Action<SavedSession, Exception> failed)
    {
        var started = new List<HostRecord>();
        foreach (var s in orphans)
        {
            if (hostedNow(s.Id))
            {
                log($"auto-resume skip session={s.Id}: a running host already holds it");
                continue;
            }
            try { started.Add(spawn(plan(s))); }
            catch (Exception ex) { failed(s, ex); }
        }
        if (orphans.Count > 0)
            log($"auto-resume after reboot/crash sessions={orphans.Count} started={started.Count} ids={string.Join(",", orphans.Select(s => s.Id))}");
        return started;
    }

    /// <summary>
    /// Whether the headless daemon resumes orphans at startup: only as <c>--daemon</c> (the WPF window starts its gateway
    /// as <c>--gateway</c> and resumes them itself), never with <see cref="DisableVariable"/> set to <c>1</c>, and never
    /// while the WPF window runs.
    /// </summary>
    internal static bool DaemonShouldResume(bool daemonMode, string? disable, bool wpfDeckRunning) =>
        daemonMode && disable != "1" && !wpfDeckRunning;

    /// <summary>
    /// The WPF window holds <see cref="Settings.WpfDeckMutexName"/> while it runs. A window from before that mutex is
    /// seen another way: the native deck holds its own lock unless it took over the WPF one at cutover, so the two
    /// locks held together mean the WPF window holds the shared one.
    /// </summary>
    internal static bool WpfDeckRunning(Func<string, bool> exists) =>
        exists(Settings.WpfDeckMutexName)
        || (exists(Settings.InstanceMutexName) && exists(Settings.NativeDeckMutexName));

    internal static bool MutexExists(string name)
    {
        if (!Mutex.TryOpenExisting(name, out var existing)) return false;
        existing.Dispose();
        return true;
    }
}

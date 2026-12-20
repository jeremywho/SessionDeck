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
    /// The saved sessions to resume: seen since <paramref name="nowMs"/> less <see cref="Window"/>, in neither
    /// <paramref name="liveIds"/> nor, for Codex, a thread some process holds open, and not ended from a phone
    /// (<paramref name="endedAt"/>, by session id) since they were last seen. The registry forgets a phone's end only
    /// while a desktop client owns it, so the file can still hold one.
    /// </summary>
    internal static List<SavedSession> ComputeOrphaned(IReadOnlyList<SavedSession> saved, IReadOnlySet<string> liveIds, Func<string, bool> codexThreadLive, long nowMs,
        IReadOnlyDictionary<string, long>? endedAt = null)
    {
        long cutoff = nowMs - (long)Window.TotalMilliseconds;
        return saved
            .Where(s => s.Id.Length > 0 && s.LastSeen >= cutoff)
            .Where(s => !liveIds.Contains(s.Id))
            .Where(s => endedAt == null || !endedAt.TryGetValue(s.Id, out long ended) || ended < s.LastSeen)
            .Where(s => s.Provider != SessionProvider.Codex || !codexThreadLive(s.Id))
            .ToList();
    }

    /// <summary>When a phone last ended each session, from <c>phone-ended.json</c>.</summary>
    internal static Dictionary<string, long> EndedByPhone(IReadOnlyDictionary<string, Gateway.PhoneEndStore.Ended> ended)
    {
        var at = new Dictionary<string, long>(StringComparer.OrdinalIgnoreCase);
        foreach (var e in ended.Values)
            if (e.SessionId.Length > 0) at[e.SessionId] = Math.Max(at.GetValueOrDefault(e.SessionId), e.AtMs);
        return at;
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
        var ended = EndedByPhone(Gateway.PhoneEndStore.Read(System.IO.Path.Combine(Settings.DataDir, Gateway.PhoneEndStore.FileName)));
        // Codex has no registry to scan, and the probe thread does not exist yet, so each saved thread is asked about alone.
        return ComputeOrphaned(saved, live, CodexScanner.IsThreadLive, DateTimeOffset.UtcNow.ToUnixTimeMilliseconds(), ended);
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
    /// moment). The look and the start happen inside <paramref name="exclusive"/>, which the WPF window and the daemon
    /// share, and a host's record is on disk before its spawn returns, so the two cannot both start one. One that cannot
    /// be planned or started is logged and the rest still start. Returns the hosts started.
    /// </summary>
    internal static List<HostRecord> ResumeAll(IReadOnlyList<SavedSession> orphans, Func<SavedSession, StartPlan> plan, Func<StartPlan, HostRecord> spawn,
        Func<string, bool> hostedNow, Action<string> log, Action<SavedSession, Exception> failed, Func<IDisposable?>? exclusive = null)
    {
        var started = new List<HostRecord>();
        foreach (var s in orphans)
        {
            try
            {
                using (exclusive?.Invoke())
                {
                    if (hostedNow(s.Id))
                    {
                        log($"auto-resume skip session={s.Id}: a running host already holds it");
                        continue;
                    }
                    started.Add(spawn(plan(s)));
                }
            }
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

    static readonly TimeSpan ResumeLockWait = TimeSpan.FromSeconds(30);

    /// <summary>
    /// Held around each look-then-start in <see cref="ResumeAll"/>. A holder that died leaves it abandoned, which still
    /// hands it over; one that is stuck past <see cref="ResumeLockWait"/> is an error for that session alone.
    /// </summary>
    internal static IDisposable ResumeLock() => ResumeLock(Settings.ResumeMutexName);

    internal static IDisposable ResumeLock(string name)
    {
        var mutex = new Mutex(false, name);
        try
        {
            bool held;
            try { held = mutex.WaitOne(ResumeLockWait); }
            catch (AbandonedMutexException) { held = true; }
            if (!held) throw new TimeoutException("another Session Deck has been resuming sessions for 30 s");
            return new Held(mutex);
        }
        catch
        {
            mutex.Dispose();
            throw;
        }
    }

    sealed class Held(Mutex mutex) : IDisposable
    {
        public void Dispose()
        {
            mutex.ReleaseMutex();
            mutex.Dispose();
        }
    }

    internal static bool MutexExists(string name)
    {
        if (!Mutex.TryOpenExisting(name, out var existing)) return false;
        existing.Dispose();
        return true;
    }
}

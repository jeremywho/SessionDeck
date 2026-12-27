using System.IO;
using SessionDeck.Host;

namespace SessionDeck;

/// <summary>A request to start a session, from the desktop dialog or from a phone.</summary>
internal sealed record StartRequest(string Provider, string Cwd, string Name = "", string Prompt = "", string Model = "", string Effort = "", bool Chat = false);

/// <summary>What gets launched for a start request: the one place both the deck and the gateway build it.</summary>
internal sealed record StartPlan(string SessionId, string Provider, string Command, string Cwd, string? Title, string Prompt, string Kind = "", HostManager.ChatRestore? Restore = null, string Profile = "");

internal static class SessionStarter
{
    public static readonly string[] Providers = { "Claude", "Heretic", "Codex", "Agy", "OpenCode", "Aeh", "Shell" };

    public static StartPlan? Plan(StartRequest r, Settings settings)
    {
        string cwd = string.IsNullOrWhiteSpace(r.Cwd) ? Environment.GetFolderPath(Environment.SpecialFolder.UserProfile) : r.Cwd.Trim();
        if (!Directory.Exists(cwd)) return null;
        string name = r.Name.Trim();
        switch (r.Provider.Trim().ToLowerInvariant())
        {
            case "claude":
            {
                string id = Guid.NewGuid().ToString();
                if (r.Chat)
                    return new StartPlan(id, "Claude", HostManager.NewClaudeChatCommand(id, name.Length > 0 ? name : null, settings.ResumeFlags, r.Model, r.Effort), cwd, name.Length > 0 ? name : null, r.Prompt, ChatStream.Kind);
                return new StartPlan(id, "Claude", HostManager.NewClaudeCommand(id, name.Length > 0 ? name : null, settings.ResumeFlags, r.Model, r.Effort), cwd, name.Length > 0 ? name : null, r.Prompt);
            }
            case "heretic":
            {
                // Claude through the claude-heretic wrapper: its own model and flags, so the ones asked for do not apply.
                // Without the wrapper there is nothing to start (the caller is told so), never plain claude instead.
                var wrapper = ClaudeProfiles.Require(ClaudeProfiles.Heretic);
                string id = Guid.NewGuid().ToString();
                string? safeTitle = name.Length > 0 && HostManager.CmdSafe(name) ? name : null;
                return new StartPlan(id, "Claude", HostManager.WrapperCommand(wrapper, id, resume: false, r.Chat, safeTitle), cwd, safeTitle, r.Prompt, r.Chat ? ChatStream.Kind : "", Profile: ClaudeProfiles.Heretic);
            }
            case "codex":
                // A chat has no thread until its app server starts one; the model and effort picked go with the first turn.
                if (r.Chat)
                    return new StartPlan("", "Codex", HostManager.CodexChatCommand(), cwd, name.Length > 0 ? name : null, r.Prompt, ChatStream.Kind, new HostManager.ChatRestore(HostManager.CodexChatMode(settings.CodexFlags), r.Effort.Trim(), r.Model.Trim()));
                return new StartPlan("", "Codex", HostManager.NewCodexCommand(settings.CodexFlags, r.Model, r.Effort), cwd, name.Length > 0 ? name : null, r.Prompt);
            case "agy":
                if (r.Chat)
                    return new StartPlan("", "Agy", HostManager.AgyChatCommand(HostManager.AgyDefaultFlags), cwd, name.Length > 0 ? name : null, r.Prompt, ChatStream.Kind, HostManager.AgyChatDefaults(r.Model, r.Effort));
                return new StartPlan("", "Agy", HostManager.NewAgyCommand(HostManager.AgyDefaultFlags), cwd, name.Length > 0 ? name : "AGY", r.Prompt);
            case "opencode":
                // The deck has OpenCode as a chat only: there is no terminal session of it to start.
                return new StartPlan("", "OpenCode", HostManager.OpenCodeChatCommand(), cwd, name.Length > 0 ? name : null, r.Prompt, ChatStream.Kind, new HostManager.ChatRestore("", r.Effort.Trim(), r.Model.Trim()));
            case "aeh":
                return new StartPlan("", "Aeh", HostManager.AehChatCommand(), cwd, name.Length > 0 ? name : null, r.Prompt, ChatStream.Kind, new HostManager.ChatRestore("", r.Effort.Trim(), r.Model.Trim()));
            case "shell":
            case "terminal":
                return new StartPlan("", "Shell", "", cwd, "Terminal", "");
            default:
                return null;
        }
    }

    public static HostRecord Start(StartPlan plan) =>
        HostManager.Spawn(plan.SessionId, plan.Provider, plan.Command, plan.Cwd, plan.Title, plan.Prompt, profile: plan.Profile, kind: plan.Kind, restore: plan.Restore);

    /// <summary>Folders a phone can pick from: the deck's recent list, home first.</summary>
    public static List<string> Folders(Settings settings)
    {
        var list = new List<string> { Environment.GetFolderPath(Environment.SpecialFolder.UserProfile) };
        foreach (var f in settings.RecentFolders)
            if (!list.Contains(f, StringComparer.OrdinalIgnoreCase)) list.Add(f);
        return list;
    }
}

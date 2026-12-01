using System.Collections;
using System.Collections.Concurrent;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;

namespace SessionDeck;

/// <summary>
/// Keeps child processes and routing-env checks aligned with Windows User/Machine Registry
/// environment variables even when Session Deck was launched (or self-updated via <c>--updated</c>)
/// from an older process with a stale environment block.
/// </summary>
internal static class FreshEnvironment
{
    static readonly string[] TrackedRoutingVariables =
    {
        "CLOUD_CODE_URL",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "OPENAI_BASE_URL",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
    };

    static readonly object Gate = new();
    static readonly HashSet<string> KnownRegistryKeys = new(StringComparer.OrdinalIgnoreCase);
    static readonly TimeSpan CacheTtl = TimeSpan.FromSeconds(10);
    static DateTime _cachedAt = DateTime.MinValue;
    static Dictionary<string, string> _cachedRegistry = new(StringComparer.OrdinalIgnoreCase);

    static readonly ConcurrentDictionary<(int Pid, long StartTicks, string Name), string?> LegacyEnvCache = new();

    /// <summary>The non-secret proxy/endpoint env var that routes a provider's CLI, or empty if none is tracked.</summary>
    internal static string RoutingVarFor(string provider) => provider switch
    {
        "Agy" => "CLOUD_CODE_URL",
        "Claude" => "ANTHROPIC_BASE_URL",
        "Codex" => "OPENAI_BASE_URL",
        _ => "",
    };

    /// <summary>Stable non-secret fingerprint of a provider's routing variable (<c>NAME=VALUE</c>, or empty when unset).</summary>
    internal static string RoutingEnvFor(string provider, Func<string, string?> read)
    {
        string name = RoutingVarFor(provider);
        if (name.Length == 0) return "";
        string value = (read(name) ?? "").Trim();
        return value.Length > 0 ? $"{name}={value}" : "";
    }

    /// <summary>Reads the current User-over-Machine Registry value of <paramref name="name"/> (short-lived cache, invalidated on WM_SETTINGCHANGE).</summary>
    internal static string? ReadCurrent(string name)
    {
        lock (Gate)
        {
            var now = DateTime.UtcNow;
            if (now - _cachedAt >= CacheTtl)
            {
                _cachedRegistry = BuildMergedRegistry(ReadScope(EnvironmentVariableTarget.Machine), ReadScope(EnvironmentVariableTarget.User));
                _cachedAt = now;
            }
            return _cachedRegistry.TryGetValue(name, out var value) ? value : null;
        }
    }

    /// <summary>Refreshes this process's own environment from Windows Machine + User Registry scopes.</summary>
    public static void RefreshProcess()
    {
        var machine = ReadScope(EnvironmentVariableTarget.Machine);
        var user = ReadScope(EnvironmentVariableTarget.User);
        if (machine.Count == 0 && user.Count == 0) return;

        var current = new Dictionary<string, string?>(StringComparer.OrdinalIgnoreCase);
        foreach (DictionaryEntry e in Environment.GetEnvironmentVariables(EnvironmentVariableTarget.Process))
            if (e.Key is string k) current[k] = e.Value as string;

        var before = new Dictionary<string, string?>(current, StringComparer.OrdinalIgnoreCase);
        HashSet<string> previousKnown;
        lock (Gate)
        {
            previousKnown = new HashSet<string>(KnownRegistryKeys, StringComparer.OrdinalIgnoreCase);
            _cachedRegistry = BuildMergedRegistry(machine, user);
            _cachedAt = DateTime.UtcNow;
            RememberKeysLocked(machine, user);
        }

        Apply(current, machine, user, previousKnown);

        foreach (var (k, v) in current)
        {
            if (!before.TryGetValue(k, out var old) || !string.Equals(old, v, StringComparison.Ordinal))
                try { Environment.SetEnvironmentVariable(k, v, EnvironmentVariableTarget.Process); } catch { }
        }
        foreach (var k in before.Keys)
        {
            if (!current.ContainsKey(k))
                try { Environment.SetEnvironmentVariable(k, null, EnvironmentVariableTarget.Process); } catch { }
        }
    }

    /// <summary>Overlays fresh Machine + User Registry environment variables onto a child process before launch.</summary>
    public static void ApplyTo(ProcessStartInfo psi)
    {
        var machine = ReadScope(EnvironmentVariableTarget.Machine);
        var user = ReadScope(EnvironmentVariableTarget.User);
        if (machine.Count == 0 && user.Count == 0) return;

        HashSet<string> previousKnown;
        lock (Gate)
        {
            previousKnown = new HashSet<string>(KnownRegistryKeys, StringComparer.OrdinalIgnoreCase);
            _cachedRegistry = BuildMergedRegistry(machine, user);
            _cachedAt = DateTime.UtcNow;
            RememberKeysLocked(machine, user);
        }

        Apply(psi.Environment, machine, user, previousKnown);
    }

    /// <summary>
    /// Pure merge of Machine and User Registry scopes onto <paramref name="target"/>:
    /// User overrides Machine, <c>PATH</c> concatenates Machine then User, process-level <c>SD_*</c>
    /// overrides are preserved, and removed routing/previously-known Registry vars are cleared.
    /// </summary>
    internal static void Apply(
        IDictionary<string, string?> target,
        IReadOnlyDictionary<string, string> machine,
        IReadOnlyDictionary<string, string> user,
        IEnumerable<string>? previouslyKnown = null)
    {
        string mergedPath = MergePath(GetIgnoreCase(machine, "PATH"), GetIgnoreCase(user, "PATH"));
        if (mergedPath.Length > 0) SetIgnoreCase(target, "PATH", mergedPath);

        foreach (var (k, v) in machine)
        {
            if (IsPath(k) || IsProtectedOverride(target, k)) continue;
            SetIgnoreCase(target, k, v);
        }
        foreach (var (k, v) in user)
        {
            if (IsPath(k) || IsProtectedOverride(target, k)) continue;
            SetIgnoreCase(target, k, v);
        }

        var toCheck = new HashSet<string>(TrackedRoutingVariables, StringComparer.OrdinalIgnoreCase);
        if (previouslyKnown != null)
            foreach (var k in previouslyKnown) toCheck.Add(k);

        foreach (var k in toCheck)
        {
            if (IsPath(k) || IsProtectedOverride(target, k)) continue;
            if (!ContainsIgnoreCase(user, k) && !ContainsIgnoreCase(machine, k))
                RemoveIgnoreCase(target, k);
        }
    }

    internal static string MergePath(string? machinePath, string? userPath)
    {
        var parts = new List<string>();
        AddPathParts(parts, machinePath);
        AddPathParts(parts, userPath);
        return string.Join(";", parts);
    }

    static void AddPathParts(List<string> into, string? raw)
    {
        if (string.IsNullOrWhiteSpace(raw)) return;
        foreach (var segment in raw.Split(';', StringSplitOptions.RemoveEmptyEntries))
        {
            string trimmed = segment.Trim();
            if (trimmed.Length > 0) into.Add(trimmed);
        }
    }

    static Dictionary<string, string> BuildMergedRegistry(IReadOnlyDictionary<string, string> machine, IReadOnlyDictionary<string, string> user)
    {
        var merged = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        foreach (var (k, v) in machine) merged[k] = v;
        foreach (var (k, v) in user) merged[k] = v;
        string path = MergePath(GetIgnoreCase(machine, "PATH"), GetIgnoreCase(user, "PATH"));
        if (path.Length > 0) merged["PATH"] = path;
        return merged;
    }

    static void RememberKeysLocked(IReadOnlyDictionary<string, string> machine, IReadOnlyDictionary<string, string> user)
    {
        foreach (var k in machine.Keys) if (!IsPath(k)) KnownRegistryKeys.Add(k);
        foreach (var k in user.Keys) if (!IsPath(k)) KnownRegistryKeys.Add(k);
    }

    static Dictionary<string, string> ReadScope(EnvironmentVariableTarget target)
    {
        var map = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        try
        {
            foreach (DictionaryEntry e in Environment.GetEnvironmentVariables(target))
                if (e.Key is string k && e.Value is string v) map[k] = v;
        }
        catch { }
        return map;
    }

    static bool IsPath(string key) => string.Equals(key, "PATH", StringComparison.OrdinalIgnoreCase);

    static bool IsProtectedOverride(IDictionary<string, string?> target, string key) =>
        key.StartsWith("SD_", StringComparison.OrdinalIgnoreCase) && ContainsKeyIgnoreCase(target, key);

    static string? GetIgnoreCase(IReadOnlyDictionary<string, string> map, string key)
    {
        if (map.TryGetValue(key, out var hit)) return hit;
        foreach (var (k, v) in map) if (string.Equals(k, key, StringComparison.OrdinalIgnoreCase)) return v;
        return null;
    }

    static bool ContainsIgnoreCase(IReadOnlyDictionary<string, string> map, string key)
    {
        if (map.ContainsKey(key)) return true;
        foreach (var k in map.Keys) if (string.Equals(k, key, StringComparison.OrdinalIgnoreCase)) return true;
        return false;
    }

    static bool ContainsKeyIgnoreCase(IDictionary<string, string?> map, string key)
    {
        if (map.ContainsKey(key)) return true;
        foreach (var k in map.Keys) if (string.Equals(k, key, StringComparison.OrdinalIgnoreCase)) return true;
        return false;
    }

    static void SetIgnoreCase(IDictionary<string, string?> map, string key, string value)
    {
        string? existing = null;
        foreach (var k in map.Keys)
            if (string.Equals(k, key, StringComparison.OrdinalIgnoreCase)) { existing = k; break; }
        map[existing ?? key] = value;
    }

    static void RemoveIgnoreCase(IDictionary<string, string?> map, string key)
    {
        var matches = map.Keys.Where(k => string.Equals(k, key, StringComparison.OrdinalIgnoreCase)).ToList();
        foreach (var k in matches) map.Remove(k);
    }

    // ---- legacy host PEB env inspection (only for hosts started before HostRecord.RoutingEnv existed) ----

    /// <summary>
    /// Reads one variable from a live host process's environment block, cached by <c>(pid, startTicks, name)</c>.
    /// Returns the value when present, <c>""</c> when the block was read and the variable is absent, or
    /// <c>null</c> when the process could not be inspected.
    /// </summary>
    internal static string? ReadHostProcessEnvVar(int pid, long startTicks, string name)
    {
        if (pid <= 0 || name.Length == 0) return null;
        return LegacyEnvCache.GetOrAdd((pid, startTicks, name.ToUpperInvariant()),
            static key => ReadProcessEnvVarCore(key.Pid, key.Name));
    }

    const uint PROCESS_QUERY_INFORMATION = 0x0400;
    const uint PROCESS_VM_READ = 0x0010;

    [StructLayout(LayoutKind.Sequential)]
    struct PROCESS_BASIC_INFORMATION
    {
        public IntPtr Reserved1;
        public IntPtr PebBaseAddress;
        public IntPtr Reserved2_0;
        public IntPtr Reserved2_1;
        public IntPtr UniqueProcessId;
        public IntPtr Reserved3;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr OpenProcess(uint dwDesiredAccess, bool bInheritHandle, int dwProcessId);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool ReadProcessMemory(IntPtr hProcess, IntPtr lpBaseAddress, byte[] lpBuffer, int dwSize, out IntPtr lpNumberOfBytesRead);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool CloseHandle(IntPtr hObject);

    [DllImport("ntdll.dll")]
    static extern int NtQueryInformationProcess(IntPtr processHandle, int processInformationClass, ref PROCESS_BASIC_INFORMATION processInformation, int processInformationLength, out int returnLength);

    static string? ReadProcessEnvVarCore(int pid, string name)
    {
        if (!Environment.Is64BitProcess) return null;
        IntPtr handle = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid);
        if (handle == IntPtr.Zero) return null;
        try
        {
            var pbi = new PROCESS_BASIC_INFORMATION();
            if (NtQueryInformationProcess(handle, 0, ref pbi, Marshal.SizeOf<PROCESS_BASIC_INFORMATION>(), out _) != 0 || pbi.PebBaseAddress == IntPtr.Zero)
                return null;

            // x64 PEB + 0x20 -> RTL_USER_PROCESS_PARAMETERS*
            var peb = new byte[0x30];
            if (!ReadProcessMemory(handle, pbi.PebBaseAddress, peb, peb.Length, out var read) || read.ToInt64() < 0x28)
                return null;
            long paramsAddr = BitConverter.ToInt64(peb, 0x20);
            if (paramsAddr == 0) return null;

            // x64 RTL_USER_PROCESS_PARAMETERS + 0x80 -> Environment*, + 0x3F0 -> EnvironmentSize
            var prm = new byte[0x400];
            if (!ReadProcessMemory(handle, new IntPtr(paramsAddr), prm, prm.Length, out read) || read.ToInt64() < 0x88)
                return null;
            long envAddr = BitConverter.ToInt64(prm, 0x80);
            if (envAddr == 0) return null;
            long envSize = read.ToInt64() >= 0x3F8 ? BitConverter.ToInt64(prm, 0x3F0) : 0;
            if (envSize <= 0 || envSize > 256 * 1024) envSize = 64 * 1024;

            var buf = new byte[(int)envSize];
            if (!ReadProcessMemory(handle, new IntPtr(envAddr), buf, buf.Length, out read) || read.ToInt64() < 4)
                return null;

            string block = Encoding.Unicode.GetString(buf, 0, (int)read.ToInt64());
            int pos = 0;
            while (pos < block.Length)
            {
                int end = block.IndexOf('\0', pos);
                if (end <= pos) break;
                var entry = block.AsSpan(pos, end - pos);
                pos = end + 1;
                int eq = entry.IndexOf('=');
                if (eq <= 0) continue;
                if (entry[..eq].Equals(name.AsSpan(), StringComparison.OrdinalIgnoreCase))
                    return entry[(eq + 1)..].ToString();
            }
            return "";
        }
        catch { return null; }
        finally { CloseHandle(handle); }
    }
}

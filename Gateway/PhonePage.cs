using System.IO;
using System.Net;
using System.Net.Http;
using System.Text.Json;
using System.Text.RegularExpressions;

namespace SessionDeck.Gateway;

/// <summary>What the gateway answers a phone that asked for the page, or for something the page fetches.</summary>
internal sealed record PhonePageAnswer(int Status, string ContentType, byte[] Body);

/// <summary>
/// One web page on the deck's own machine that a paired phone may read through the gateway: a
/// dashboard that listens on loopback, shown on the phone wherever the phone is. It is named in
/// <c>phone-page.json</c> beside the settings:
/// <code>{ "name": "Usage", "url": "http://127.0.0.1:9000/", "paths": ["/api/usage"] }</code>
/// <para>It is a narrow way through, not a proxy. The phone never says where to go: it asks for the
/// page or for one of the listed paths, by GET, and the gateway fetches that from the configured
/// place and nothing else. Whatever the page can change (it may have buttons that POST) cannot be
/// reached from the phone. Only loopback is allowed, redirects are not followed, and an answer over
/// <see cref="MostBytes"/> is refused.</para>
/// </summary>
internal sealed class PhonePage
{
    public const string FileName = "phone-page.json";
    public const int MostBytes = 2 * 1024 * 1024;

    static readonly Regex SafePath = new(@"^(/[A-Za-z0-9._~-]+)+/?$", RegexOptions.Compiled);
    static readonly Regex SafeId = new(@"^[a-z0-9][a-z0-9-]{0,31}$", RegexOptions.Compiled);
    static readonly Regex SafeIcon = new(@"^[a-z0-9.]{1,40}$", RegexOptions.Compiled);
    static readonly string[] Shown = { "text/html", "application/json", "text/css", "text/javascript", "application/javascript", "text/plain", "image/svg+xml", "image/png" };

    public string Id { get; }
    public string Name { get; }
    /// <summary>SF Symbol name shown on the phone toolbar.</summary>
    public string Icon { get; }
    /// <summary>The page itself.</summary>
    public Uri Page { get; }
    /// <summary>What the page fetches from its own server, each an absolute path.</summary>
    public IReadOnlyList<string> Paths { get; }
    /// <summary>True for a public HTTPS dashboard opened directly by the phone (never proxied by the gateway).</summary>
    public bool IsDirect { get; }
    /// <summary>Optional same-origin path on a direct HTTPS dashboard where the phone POSTs <see cref="AuthToken"/> as a Bearer token to obtain a session cookie.</summary>
    public string? AuthPath { get; }
    public string? AuthToken { get; }

    PhonePage(string id, string name, string icon, Uri page, IReadOnlyList<string> paths, bool isDirect, string? authPath = null, string? authToken = null) =>
        (Id, Name, Icon, Page, Paths, IsDirect, AuthPath, AuthToken) = (id, name, icon, page, paths, isDirect, authPath, authToken);

    /// <summary>The first loopback page the file names; null when there is no file or no loopback page.</summary>
    public static PhonePage? Load(string file)
    {
        try { return File.Exists(file) ? Parse(File.ReadAllText(file)) : null; }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException) { return null; }
    }

    /// <summary>All pages named in the file (single object or JSON array, loopback and direct HTTPS).</summary>
    public static IReadOnlyList<PhonePage> LoadAll(string file)
    {
        try { return File.Exists(file) ? ParseAll(File.ReadAllText(file)) : Array.Empty<PhonePage>(); }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException) { return Array.Empty<PhonePage>(); }
    }

    public static PhonePage? Parse(string json)
    {
        try
        {
            using var doc = JsonDocument.Parse(json);
            if (doc.RootElement.ValueKind != JsonValueKind.Object) return null;
            return ParseEntry(doc.RootElement, allowDirect: false);
        }
        catch (JsonException) { return null; }
    }

    public static IReadOnlyList<PhonePage> ParseAll(string json)
    {
        try
        {
            using var doc = JsonDocument.Parse(json);
            var root = doc.RootElement;
            if (root.ValueKind == JsonValueKind.Object)
            {
                if (root.TryGetProperty("pages", out var nested)) return nested.ValueKind == JsonValueKind.Array ? ParseArray(nested) : Array.Empty<PhonePage>();
                var single = ParseEntry(root, allowDirect: true);
                return single != null ? new[] { single } : Array.Empty<PhonePage>();
            }
            if (root.ValueKind != JsonValueKind.Array) return Array.Empty<PhonePage>();
            return ParseArray(root);
        }
        catch (JsonException) { return Array.Empty<PhonePage>(); }
    }

    static IReadOnlyList<PhonePage> ParseArray(JsonElement array)
    {
        var list = new List<PhonePage>();
        var used = new HashSet<string>(StringComparer.Ordinal);
        foreach (var item in array.EnumerateArray())
        {
            if (item.ValueKind != JsonValueKind.Object) return Array.Empty<PhonePage>();
            var parsed = ParseEntry(item, allowDirect: true);
            if (parsed == null) return Array.Empty<PhonePage>();
            string id = parsed.Id;
            int suffix = 2;
            while (!used.Add(id)) id = $"{parsed.Id}-{suffix++}";
            list.Add(id == parsed.Id ? parsed : new PhonePage(id, parsed.Name, parsed.Icon, parsed.Page, parsed.Paths, parsed.IsDirect, parsed.AuthPath, parsed.AuthToken));
        }
        return list;
    }

    static PhonePage? ParseEntry(JsonElement root, bool allowDirect)
    {
        string name = root.TryGetProperty("name", out var n) && n.ValueKind == JsonValueKind.String ? n.GetString()!.Trim() : "";
        string url = root.TryGetProperty("url", out var u) && u.ValueKind == JsonValueKind.String ? u.GetString()! : "";
        if (name.Length is 0 or > 40 || name.Any(char.IsControl)) return null;
        if (!Uri.TryCreate(url, UriKind.Absolute, out var page) || page.UserInfo.Length > 0) return null;

        bool loopback = page.Scheme == "http" && page.IsLoopback && page.Query.Length == 0 && page.Fragment.Length == 0;
        bool direct = allowDirect && page.Scheme == "https" && !page.IsLoopback;
        if (!loopback && !direct) return null;

        string id = Slugify(name);
        if (root.TryGetProperty("id", out var idProp))
        {
            if (idProp.ValueKind != JsonValueKind.String || idProp.GetString() is not { } rawId || !SafeId.IsMatch(rawId)) return null;
            id = rawId;
        }

        string icon = direct ? "server.rack" : "chart.bar";
        if (root.TryGetProperty("icon", out var iconProp))
        {
            if (iconProp.ValueKind != JsonValueKind.String || iconProp.GetString() is not { } rawIcon || !SafeIcon.IsMatch(rawIcon)) return null;
            icon = rawIcon;
        }

        var paths = new List<string>();
        if (root.TryGetProperty("paths", out var listed))
        {
            if (listed.ValueKind != JsonValueKind.Array) return null;
            foreach (var entry in listed.EnumerateArray())
            {
                if (entry.ValueKind != JsonValueKind.String || entry.GetString() is not { } path || !SafePath.IsMatch(path) || path.Contains("..")) return null;
                paths.Add(path);
            }
            if (direct && paths.Count > 0) return null;
        }

        string? authPath = null;
        string? authToken = null;
        if (root.TryGetProperty("authPath", out var authPathProp) && authPathProp.ValueKind != JsonValueKind.Null)
        {
            if (!direct || authPathProp.ValueKind != JsonValueKind.String || authPathProp.GetString() is not { } rawAuthPath || !SafePath.IsMatch(rawAuthPath) || rawAuthPath.Contains("..")) return null;
            authPath = rawAuthPath;
        }
        if (root.TryGetProperty("token", out var tokenProp) && tokenProp.ValueKind != JsonValueKind.Null)
        {
            if (!direct || tokenProp.ValueKind != JsonValueKind.String || tokenProp.GetString() is not { } rawToken || rawToken.Length is 0 or > 256 || rawToken.Any(c => char.IsControl(c) || char.IsWhiteSpace(c))) return null;
            authToken = rawToken;
        }
        if ((authPath == null) != (authToken == null)) return null;

        return new PhonePage(id, name, icon, page, paths, direct, authPath, authToken);
    }

    static string Slugify(string name)
    {
        var sb = new System.Text.StringBuilder();
        bool dash = false;
        foreach (char c in name.ToLowerInvariant())
        {
            if (c is (>= 'a' and <= 'z') or (>= '0' and <= '9')) { sb.Append(c); dash = false; }
            else if (!dash && sb.Length > 0) { sb.Append('-'); dash = true; }
            if (sb.Length >= 32) break;
        }
        string slug = sb.ToString().TrimEnd('-');
        return slug.Length > 0 && SafeId.IsMatch(slug) ? slug : "page";
    }

    /// <summary>
    /// Where a request path under <c>/page</c> or <c>/pages/&lt;id&gt;</c> leads: the page for the
    /// root, a listed path for a sub-path, and null for anything else (or for any direct HTTPS page).
    /// </summary>
    public Uri? Target(string requestPath)
    {
        if (IsDirect) return null;
        if (requestPath is "/page" or "/page/") return Page;
        if (requestPath.StartsWith("/page/", StringComparison.Ordinal))
        {
            string path = requestPath["/page".Length..];
            return Paths.Contains(path, StringComparer.Ordinal) ? new Uri(Page, path) : null;
        }
        string prefix = "/pages/" + Id;
        if (requestPath == prefix || requestPath == prefix + "/") return Page;
        if (requestPath.StartsWith(prefix + "/", StringComparison.Ordinal))
        {
            string path = requestPath[prefix.Length..];
            return Paths.Contains(path, StringComparer.Ordinal) ? new Uri(Page, path) : null;
        }
        return null;
    }

    public async Task<PhonePageAnswer> Read(string requestPath, HttpClient http, CancellationToken cancel = default)
    {
        if (Target(requestPath) is not { } target) return Said(404, "Not part of the page.");
        try
        {
            using var response = await http.GetAsync(target, HttpCompletionOption.ResponseHeadersRead, cancel);
            if (response.StatusCode != HttpStatusCode.OK) return Said(502, $"{Name} answered {(int)response.StatusCode}.");
            if (response.Content.Headers.ContentLength > MostBytes) return Said(502, $"{Name} sent more than can be shown.");
            await using var body = await response.Content.ReadAsStreamAsync(cancel);
            var kept = new MemoryStream();
            var buffer = new byte[64 * 1024];
            int read;
            while ((read = await body.ReadAsync(buffer, cancel)) > 0)
            {
                if (kept.Length + read > MostBytes) return Said(502, $"{Name} sent more than can be shown.");
                kept.Write(buffer, 0, read);
            }
            string media = response.Content.Headers.ContentType?.MediaType?.ToLowerInvariant() ?? "";
            if (!Shown.Contains(media)) return Said(502, $"{Name} sent something that is not a page.");
            bool text = media.StartsWith("text/", StringComparison.Ordinal) || media.EndsWith("json", StringComparison.Ordinal) || media.EndsWith("javascript", StringComparison.Ordinal);
            return new PhonePageAnswer(200, text ? media + "; charset=utf-8" : media, kept.ToArray());
        }
        catch (Exception e) when (e is HttpRequestException or TaskCanceledException or IOException)
        {
            return Said(502, $"{Name} is not answering on the deck's computer.");
        }
    }

    static PhonePageAnswer Said(int status, string message) => new(status, "text/plain; charset=utf-8", System.Text.Encoding.UTF8.GetBytes(message));

    /// <summary>How the page is fetched: straight from this machine, no proxy, no redirect followed, and not for long.</summary>
    public static HttpClient Fetcher() => new(new SocketsHttpHandler { AllowAutoRedirect = false, UseProxy = false, UseCookies = false, ConnectTimeout = TimeSpan.FromSeconds(3) }) { Timeout = TimeSpan.FromSeconds(12) };
}

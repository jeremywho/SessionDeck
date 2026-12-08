using System.IO;
using System.Text.RegularExpressions;

namespace SessionDeck.Host;

/// <summary>
/// Saves attached documents (PDFs) sent by a viewer to disk on the host so agents whose wire
/// protocol has no native binary document block (ACP / Codex) can read them with their own tools.
/// </summary>
internal static class ChatAttachments
{
    public const int MaxBytes = 25 * 1024 * 1024;
    static readonly TimeSpan Retention = TimeSpan.FromDays(7);
    static readonly Regex ReferenceLine = new(@"^\[Attached PDF: (?<name>.+?) -> (?<path>.+)\]$", RegexOptions.Compiled);

    public readonly record struct SavedDocument(string Name, string Path, int Base64Length);

    public static string DefaultDirectory => Path.Combine(Path.GetTempPath(), "sessiondeck-attachments");

    /// <summary>
    /// Decodes a base64 document payload and writes it to a unique subfolder under <paramref name="rootDir"/>.
    /// Returns null if the data is empty, invalid base64, or exceeds <see cref="MaxBytes"/>.
    /// </summary>
    public static SavedDocument? SavePdf(string? title, string base64Data, string? rootDir = null)
    {
        if (string.IsNullOrWhiteSpace(base64Data)) return null;
        // Fast upper-bound check before allocating the decoded byte array.
        if ((long)base64Data.Length * 3 / 4 > MaxBytes + 4) return null;
        byte[] bytes;
        try { bytes = Convert.FromBase64String(base64Data); }
        catch (FormatException) { return null; }
        if (bytes.Length == 0 || bytes.Length > MaxBytes) return null;

        string name = SafePdfName(title);
        string root = string.IsNullOrEmpty(rootDir) ? DefaultDirectory : rootDir;
        PruneOld(root);
        string folder = Path.Combine(root, $"{DateTime.UtcNow:yyyyMMdd-HHmmss}-{Guid.NewGuid():N}"[..24]);
        Directory.CreateDirectory(folder);
        string fullPath = Path.Combine(folder, name);
        File.WriteAllBytes(fullPath, bytes);
        return new SavedDocument(name, fullPath, base64Data.Length);
    }

    public static string SafePdfName(string? title)
    {
        string raw = (title ?? "").Trim();
        int slash = raw.LastIndexOfAny(new[] { '/', '\\' });
        if (slash >= 0) raw = raw[(slash + 1)..];
        var invalid = Path.GetInvalidFileNameChars();
        var cleaned = new string(raw.Where(c => !invalid.Contains(c) && !char.IsControl(c) && c != ']' && c != '[').ToArray()).Trim(' ', '.');
        if (cleaned.Length == 0) cleaned = "attachment.pdf";
        if (!cleaned.EndsWith(".pdf", StringComparison.OrdinalIgnoreCase)) cleaned += ".pdf";
        if (cleaned.Length > 100) cleaned = cleaned[..96].TrimEnd(' ', '.') + ".pdf";
        return cleaned;
    }

    public static string FormatReference(string name, string path) => $"[Attached PDF: {name} -> {path}]";

    /// <summary>
    /// Splits any <see cref="FormatReference"/> lines out of a user message's text so the viewer
    /// shows document attachment chips instead of host temp file paths.
    /// </summary>
    public static (string Text, List<string> Documents) ExtractReferences(string text)
    {
        var docs = new List<string>();
        if (string.IsNullOrEmpty(text) || !text.Contains("[Attached PDF:", StringComparison.Ordinal))
            return (text, docs);
        var kept = new List<string>();
        foreach (var rawLine in text.Split('\n'))
        {
            string line = rawLine.TrimEnd('\r');
            var m = ReferenceLine.Match(line.Trim());
            if (m.Success) docs.Add(m.Groups["name"].Value);
            else kept.Add(line);
        }
        if (docs.Count == 0) return (text, docs);
        return (string.Join('\n', kept).Trim(), docs);
    }

    static void PruneOld(string root)
    {
        try
        {
            if (!Directory.Exists(root)) return;
            var cutoff = DateTime.UtcNow - Retention;
            foreach (var dir in Directory.GetDirectories(root))
            {
                try
                {
                    if (Directory.GetCreationTimeUtc(dir) < cutoff) Directory.Delete(dir, recursive: true);
                }
                catch { }
            }
        }
        catch { }
    }
}

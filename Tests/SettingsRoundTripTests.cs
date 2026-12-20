using System.IO;
using System.Text.Json;
using Xunit;

namespace SessionDeck.Tests;

public class SettingsRoundTripTests
{
    [Fact]
    public void Session_groups_survive_a_save_and_load()
    {
        var s = new Settings { RowOrder = Settings.RowOrderName };
        s.SessionGroups.Add(new SessionGroup { Name = "bz", Collapsed = true, Members = { "sid-1", "sid-2" } });
        var back = JsonSerializer.Deserialize<Settings>(JsonSerializer.Serialize(s))!;
        var g = Assert.Single(back.SessionGroups);
        Assert.Equal("bz", g.Name);
        Assert.True(g.Collapsed);
        Assert.Equal(new[] { "sid-1", "sid-2" }, g.Members);
        Assert.Equal(Settings.RowOrderName, back.RowOrder);
    }

    /// <summary>
    /// The in-place update swap runs an older build against a newer file whenever an update rolls
    /// back, and that build saves on launch. Nested keys it does not know used to be dropped there.
    /// </summary>
    [Fact]
    public void Nested_keys_this_build_does_not_know_are_written_back_unchanged()
    {
        string json = "{\"Deck\":{\"Focused\":1,\"Split\":\"rows\",\"Columns\":[{\"Hosts\":[\"a\"],\"Pinned\":[true]}]}," +
                      "\"SessionGroups\":[{\"Name\":\"bz\",\"Color\":\"#f00\",\"Members\":[\"s\"]}]}";
        var s = JsonSerializer.Deserialize<Settings>(json)!;
        using var doc = JsonDocument.Parse(JsonSerializer.Serialize(s));
        var root = doc.RootElement;
        Assert.Equal("rows", root.GetProperty("Deck").GetProperty("Split").GetString());
        Assert.Equal("[true]", root.GetProperty("Deck").GetProperty("Columns")[0].GetProperty("Pinned").GetRawText());
        Assert.Equal("#f00", root.GetProperty("SessionGroups")[0].GetProperty("Color").GetString());
    }

    [Fact]
    public void Deck_layout_window_state_and_groups_survive_a_save_and_load()
    {
        var s = new Settings { WindowMaximized = true, WindowLeft = 10, WindowTop = 20, WindowWidth = 3413, WindowHeight = 1392, Zoom = 1.2 };
        s.Deck = new DeckLayout
        {
            Focused = 2,
            Columns = { new DeckColumn { Hosts = { "a", "b" }, Sessions = { "s-a", "s-b" }, Active = "b", Fraction = 0.25 } },
            ClosedHosts = { "c" },
            ClosedSessions = { "s-c" },
        };
        var back = JsonSerializer.Deserialize<Settings>(JsonSerializer.Serialize(s))!;
        Assert.True(back.WindowMaximized);
        Assert.Equal((10.0, 20.0, 3413.0, 1392.0, 1.2), (back.WindowLeft!.Value, back.WindowTop!.Value, back.WindowWidth, back.WindowHeight, back.Zoom));
        var col = Assert.Single(back.Deck.Columns);
        Assert.Equal(new[] { "a", "b" }, col.Hosts);
        Assert.Equal(new[] { "s-a", "s-b" }, col.Sessions);
        Assert.Equal(("b", 0.25), (col.Active, col.Fraction));
        Assert.Equal(2, back.Deck.Focused);
        Assert.Equal(new[] { "c" }, back.Deck.ClosedHosts);
        Assert.Equal(new[] { "s-c" }, back.Deck.ClosedSessions);
    }

    [Fact]
    public void A_settings_file_written_before_the_desktop_layout_fields_loads_their_defaults()
    {
        string dir = Path.Combine(Path.GetTempPath(), "sd-settings-defaults-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(dir);
        try
        {
            string path = Path.Combine(dir, "settings.json");
            File.WriteAllText(path, "{\"Theme\":\"Light\",\"Zoom\":1.25,\"WindowWidth\":1200,\"FlagsVersion\":2}");

            foreach (var s in new[] { Settings.Load(path), Settings.Peek(path), JsonSerializer.Deserialize<Settings>(File.ReadAllText(path))! })
            {
                Assert.Equal(("Light", 1.25, 1200.0), (s.Theme, s.Zoom, s.WindowWidth));
                Assert.Equal(0.0, s.SidebarWidth);
                Assert.Equal(1.0, s.ChatZoom);
                Assert.Null(s.ChatColumnWidth);
                Assert.Null(s.Unknown);
            }
        }
        finally { try { Directory.Delete(dir, recursive: true); } catch { } }
    }

    [Fact]
    public void Desktop_layout_fields_survive_a_save_and_load()
    {
        var s = new Settings { SidebarWidth = 312.5, ChatZoom = 1.3, ChatColumnWidth = 1040 };
        var back = JsonSerializer.Deserialize<Settings>(JsonSerializer.Serialize(s))!;
        Assert.Equal((312.5, 1.3, (double?)1040), (back.SidebarWidth, back.ChatZoom, back.ChatColumnWidth));

        var cleared = JsonSerializer.Deserialize<Settings>(JsonSerializer.Serialize(new Settings { ChatColumnWidth = null }))!;
        Assert.Null(cleared.ChatColumnWidth);
    }

    [Fact]
    public void Keys_this_build_does_not_know_are_written_back_unchanged()
    {
        string json = "{\"TerminalOpacity\": 90, \"FutureThing\": {\"a\": [1, 2]}, \"FutureFlag\": true}";
        var s = JsonSerializer.Deserialize<Settings>(json)!;
        Assert.Equal(90, s.TerminalOpacity);
        using var doc = JsonDocument.Parse(JsonSerializer.Serialize(s));
        Assert.Equal("[1,2]", doc.RootElement.GetProperty("FutureThing").GetProperty("a").GetRawText());
        Assert.True(doc.RootElement.GetProperty("FutureFlag").GetBoolean());
    }

    [Fact]
    public void Pull_request_pane_settings_survive_a_save_and_load()
    {
        var s = new Settings { PrPaneIntroduced = true };
        var back = JsonSerializer.Deserialize<Settings>(JsonSerializer.Serialize(s))!;
        Assert.True(back.PrPaneIntroduced);
        Assert.False(new Settings().PrPaneIntroduced);
    }

    [Fact]
    public void Pull_request_roots_and_expanded_series_survive_a_save_and_load()
    {
        var s = new Settings { PrRepoRoots = { @"E:\src" }, PrExpandedSeries = { "acme/web|Sweep" } };
        var back = JsonSerializer.Deserialize<Settings>(JsonSerializer.Serialize(s))!;
        Assert.Equal(new[] { @"C:\Repos", @"C:\Data\Repos", @"E:\src" }, back.PrRepoRoots);
        Assert.Equal(new[] { "acme/web|Sweep" }, back.PrExpandedSeries);
    }

    [Fact]
    public void Collapsed_pull_request_sections_survive_a_save_and_load()
    {
        var s = new Settings { PrCollapsedSections = { "Draft" } };
        Assert.Equal(new[] { "Draft" }, JsonSerializer.Deserialize<Settings>(JsonSerializer.Serialize(s))!.PrCollapsedSections);
    }

    [Fact]
    public void Relay_settings_round_trip()
    {
        var s = new Settings();
        s.Gateway.Relay.Enabled = true;
        s.Gateway.Relay.Key = new string('a', 32) + new string('b', 32);
        s.Gateway.Relay.PublicUrl = "https://x.example";
        var back = JsonSerializer.Deserialize<Settings>(JsonSerializer.Serialize(s))!;
        Assert.True(back.Gateway.Relay.Enabled);
        Assert.Equal(new string('a', 32) + new string('b', 32), back.Gateway.Relay.Key);
        Assert.Equal("https://x.example", back.Gateway.Relay.PublicUrl);
    }

    [Fact]
    public void Gateway_settings_keep_keys_this_build_does_not_know()
    {
        var s = JsonSerializer.Deserialize<Settings>("{\"Gateway\":{\"Enabled\":true,\"Port\":7420,\"Future\":{\"a\":1}}}")!;
        using var doc = JsonDocument.Parse(JsonSerializer.Serialize(s));
        Assert.Equal(1, doc.RootElement.GetProperty("Gateway").GetProperty("Future").GetProperty("a").GetInt32());
    }

    [Fact]
    public void Relay_defaults_match_the_deployment()
    {
        var r = new RelaySettings();
        Assert.False(r.Enabled);
        Assert.Equal("0a.gg", r.SshHost);
        Assert.Equal(2222, r.SshPort);
        Assert.Equal("sdtunnel", r.SshUser);
        Assert.Equal(8103, r.RemotePort);
        Assert.Equal("https://sessiondeck.0a.gg", r.PublicUrl);
        Assert.Equal("", r.Key);
    }
}

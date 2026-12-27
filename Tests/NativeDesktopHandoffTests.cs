using Xunit;

namespace SessionDeck.Tests;

public class NativeDesktopHandoffTests
{
    const string Exe = @"C:\Users\me\AppData\Local\Programs\SessionDeck\SessionDeck.exe";
    const string Desktop = @"C:\Users\me\AppData\Local\Programs\SessionDeck\sessiondeck-desktop.exe";

    static Func<string, bool> Present(params string[] files) =>
        p => files.Contains(p, StringComparer.OrdinalIgnoreCase);

    [Theory]
    [InlineData("")]
    [InlineData("--updated")]
    [InlineData("--cutover --updated")]
    public void A_bare_launch_hands_off_to_the_native_deck_beside_it(string line)
    {
        string[] args = line.Split(' ', StringSplitOptions.RemoveEmptyEntries);
        Assert.Equal(Desktop, Program.ResolveNativeDesktopHandoff(args, Exe, null, Present(Desktop)));
    }

    [Fact]
    public void Without_the_native_deck_beside_it_the_launch_stays_in_wpf()
    {
        Assert.Null(Program.ResolveNativeDesktopHandoff([], Exe, null, Present()));
        Assert.Null(Program.ResolveNativeDesktopHandoff([], Exe, null, Present(@"C:\elsewhere\sessiondeck-desktop.exe")));
        Assert.Null(Program.ResolveNativeDesktopHandoff([], null, null, Present(Desktop)));
        Assert.Null(Program.ResolveNativeDesktopHandoff([], "", null, Present(Desktop)));
    }

    [Theory]
    [InlineData("1")]
    [InlineData("true")]
    [InlineData("TRUE")]
    [InlineData(" True ")]
    public void Sd_use_wpf_keeps_the_wpf_deck(string env)
    {
        Assert.Null(Program.ResolveNativeDesktopHandoff([], Exe, env, Present(Desktop)));
    }

    [Theory]
    [InlineData("")]
    [InlineData("0")]
    [InlineData("false")]
    public void Any_other_sd_use_wpf_value_still_hands_off(string env)
    {
        Assert.Equal(Desktop, Program.ResolveNativeDesktopHandoff([], Exe, env, Present(Desktop)));
    }

    [Fact]
    public void The_wpf_flag_keeps_the_wpf_deck()
    {
        Assert.Null(Program.ResolveNativeDesktopHandoff(["--wpf"], Exe, null, Present(Desktop)));
        Assert.Null(Program.ResolveNativeDesktopHandoff(["--updated", "--wpf"], Exe, null, Present(Desktop)));
    }

    [Theory]
    [InlineData("--host")]
    [InlineData("--gateway")]
    [InlineData("--daemon")]
    [InlineData("--start")]
    [InlineData("--sessions")]
    [InlineData("--send")]
    [InlineData("--rename")]
    [InlineData("--hook")]
    [InlineData("--list")]
    [InlineData("--prs")]
    [InlineData("--windows")]
    public void A_headless_command_never_hands_off(string command)
    {
        var asked = new List<string>();
        Assert.Null(Program.ResolveNativeDesktopHandoff([command, "x", "y"], Exe, null, p => { asked.Add(p); return true; }));
        Assert.Empty(asked);
    }

    [Fact]
    public void The_shortcut_points_at_the_native_deck_once_it_is_installed()
    {
        const string dir = @"C:\Users\me\AppData\Local\Programs\SessionDeck";
        Assert.Equal(Desktop, Installer.ShortcutTarget(dir, Present(Desktop)));
        Assert.Equal(Exe, Installer.ShortcutTarget(dir, Present(Exe)));
        Assert.Equal(Exe, Installer.ShortcutTarget(dir, Present()));
    }
}

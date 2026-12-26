using System.Collections.ObjectModel;
using System.ComponentModel;
using System.Text.Json;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using SessionDeck.Host;

namespace SessionDeck;

/// <summary>
/// Editor-group layout over one <see cref="DeckBrowser"/>: columns ("groups"), each with its own tab
/// strip and one visible tab. The page positions every group's visible terminal side by side and
/// owns the draggable dividers; it reports focus and divider moves back so the strips follow.
/// </summary>
internal partial class DeckPane : UserControl
{
    internal sealed class DeckTab : INotifyPropertyChanged
    {
        public TerminalView View { get; }
        public DeckTab(TerminalView v) { View = v; }

        public string Title => StripMark(View.Title);
        public string Glyph => View.Host.Provider switch { "Codex" => "◆", "Shell" => ">", "Agy" => "◈", "OpenCode" => "◇", "Aeh" => "✦", _ => "✳" };

        /// <summary>Claude titles its own window "✳ …" (a spinner while it works); the tab already leads with a mark.</summary>
        internal static string StripMark(string t) => TitleMarks.Strip(t);
        public Brush GlyphBrush =>
            Application.Current.TryFindResource(View.Host.Provider == "Codex" ? "CodexMarkBrush" : "ClaudeMarkBrush") as Brush ?? Brushes.Gray;
        public Visibility ExitedVisibility => View.Exited ? Visibility.Visible : Visibility.Collapsed;
        public string Tooltip => $"{StripMark(View.Title)}\n{View.Host.Cwd}\n{View.Host.Provider}{(View.Host.IsChat ? " chat" : "")}{(View.Host.Profile.Length > 0 ? " as " + View.Host.Profile : "")} · session {View.Host.SessionId}\nhost pid {View.Host.HostPid} · child pid {View.Host.ChildPid}";

        bool _active;
        /// <summary>The tab its group is showing.</summary>
        public bool IsActive
        {
            get => _active;
            set { if (_active != value) { _active = value; Raise(nameof(IsActive)); } }
        }

        bool _foreground;
        /// <summary>The active tab of the focused group: where typing goes.</summary>
        public bool IsForeground
        {
            get => _foreground;
            set { if (_foreground != value) { _foreground = value; Raise(nameof(IsForeground)); } }
        }

        public event PropertyChangedEventHandler? PropertyChanged;
        public void Raise(string name) => PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(name));
    }

    /// <summary>Every tab, in column order then strip order. Kept for callers that only care which hosts are open.</summary>
    public ObservableCollection<DeckTab> Tabs { get; } = new();
    readonly DeckModel<DeckTab> _model = new(t => t.View.Host);
    List<DeckGroup<DeckTab>> Groups => _model.Groups;
    readonly DeckBrowser _browser;
    bool _dark = true;
    Point _dragStart;
    DeckTab? _dragCandidate;

    public event Action? TabsChanged;

    /// <summary>Columns, tabs, active tabs or widths changed; the window persists <see cref="Layout"/>.</summary>
    public event Action? LayoutChanged;

    /// <summary>The tab's menu asked for a restart; the window owns the resume logic.</summary>
    public event Action<DeckTab>? RestartRequested;

    /// <summary>An Antigravity chat's /mcp overlay asked to open the AGY CLI terminal for OAuth sign-in.</summary>
    public event Action<DeckTab, string>? McpAuthRequested;

    /// <summary>A column's "+" asked for a new session there: "claude", "codex" or "shell". The column is focused first.</summary>
    public event Action<string>? NewSessionRequested;

    /// <summary>A pull requests message: prRefresh, prToggleSeries or focusSession.</summary>
    public event Action<string, JsonElement>? PrMessage;
    /// <summary>A list-navigation key (F13 to F16) pressed while a terminal had the focus; the page keeps it from the CLI.</summary>
    public event Action<string>? ListKey;

    /// <summary>The page reloaded; anything it showed besides terminals has to be sent again.</summary>
    public event Action? PageReloaded;

    public bool HasPrPane => _model.PrPane != null;

    public void IntroducePrPane() { if (_model.IntroducePrPane() != null) Changed(); }

    public void PostToPage(object message) => _browser.Post(message);

    void RequestNew(object sender, string kind)
    {
        if (sender is FrameworkElement { Tag: DeckGroup<DeckTab> g } && Groups.Contains(g)) { _model.Focused = Groups.IndexOf(g); Mark(); }
        NewSessionRequested?.Invoke(kind);
    }

    internal const string DefaultNewSessionKind = "agy-chat";

    void NewInGroup_Click(object sender, RoutedEventArgs e) => RequestNew(sender, DefaultNewSessionKind);
    void NewInGroup_RightClick(object sender, MouseButtonEventArgs e)
    {
        if (sender is FrameworkElement { ContextMenu: { } menu } fe)
        {
            ShowPrPaneItem(menu);
            // The Heretic items are there only when claude-heretic is: its script on the path, saying where it keeps its files.
            var heretic = ClaudeProfiles.Wrapper(ClaudeProfiles.Heretic) != null ? Visibility.Visible : Visibility.Collapsed;
            foreach (var item in menu.Items.OfType<MenuItem>().Where(m => m.Uid == "Heretic")) item.Visibility = heretic;
            menu.PlacementTarget = fe;
            Dispatcher.BeginInvoke(() => menu.IsOpen = true);
        }
        e.Handled = true;
    }
    void NewClaudeMenu_Click(object sender, RoutedEventArgs e) => RequestNew(sender, "claude");
    void NewChatMenu_Click(object sender, RoutedEventArgs e) => RequestNew(sender, "chat");
    void NewHereticChatMenu_Click(object sender, RoutedEventArgs e) => RequestNew(sender, "heretic-chat");
    void NewHereticMenu_Click(object sender, RoutedEventArgs e) => RequestNew(sender, "heretic");
    void NewCodexMenu_Click(object sender, RoutedEventArgs e) => RequestNew(sender, "codex");
    void NewCodexChatMenu_Click(object sender, RoutedEventArgs e) => RequestNew(sender, "codex-chat");
    void NewShellMenu_Click(object sender, RoutedEventArgs e) => RequestNew(sender, "shell");
    void NewAgyMenu_Click(object sender, RoutedEventArgs e) => RequestNew(sender, "agy");
    void NewAgyChatMenu_Click(object sender, RoutedEventArgs e) => RequestNew(sender, "agy-chat");
    void NewOpenCodeChatMenu_Click(object sender, RoutedEventArgs e) => RequestNew(sender, "opencode-chat");
    void NewAehChatMenu_Click(object sender, RoutedEventArgs e) => RequestNew(sender, "aeh-chat");

    public DeckPane()
    {
        InitializeComponent();
        DataContext = this;
        _browser = new DeckBrowser(_dark) { Margin = new Thickness(3, 0, 6, 6) };
        _browser.HostLookup = id => FindByHost(id)?.View.Host;
        _browser.Message += Route;
        _browser.Ready += ReopenAll;
        _browser.PageMessage += (type, root) => RoutePage(type, root);
        Body.Children.Add(_browser);
        Loaded += (_, _) => _browser.Start();
    }

    public bool HasTabs => Tabs.Count > 0;
    public DeckTab? Active => FocusedGroup?.Active;
    public IEnumerable<HostRecord> OpenHosts => Tabs.Select(t => t.View.Host);

    DeckGroup<DeckTab>? FocusedGroup => _model.FocusedGroup;
    DeckGroup<DeckTab>? GroupOf(DeckTab tab) => _model.GroupOf(tab);

    public DeckTab? FindBySession(string sessionId) =>
        string.IsNullOrEmpty(sessionId) ? null
        : Tabs.FirstOrDefault(t => string.Equals(t.View.Host.SessionId, sessionId, StringComparison.OrdinalIgnoreCase));

    public DeckTab? FindByHost(string hostId) => _model.FindByHost(hostId);

    void Route(string hostId, string type, JsonElement root)
    {
        if (RoutePage(type, root)) return;
        var tab = FindByHost(hostId);
        if (tab == null) return;
        if (type == "dropTab")
        {
            var pinned = _model.Pinned;
            if (pinned.Count == 0) return;
            var target = pinned[Math.Clamp(root.GetProperty("group").GetInt32(), 0, pinned.Count - 1)];
            int ti = Groups.IndexOf(target);
            string side = root.GetProperty("side").GetString() ?? "";
            if (target.IsPrPane && side is not ("left" or "right")) side = "right";
            switch (side)
            {
                case "left": SplitAt(tab, ti, ti); break;
                case "right": SplitAt(tab, ti + 1, ti); break;
                default: MoveTo(tab, target, target.Tabs.Count); break;
            }
            return;
        }
        if (type == "focused")
        {
            var g = GroupOf(tab);
            if (g != null && Groups.IndexOf(g) != _model.Focused) { _model.Focused = Groups.IndexOf(g); Mark(); LayoutChanged?.Invoke(); }
            return;
        }
        if (type == "restartHost")
        {
            RestartRequested?.Invoke(tab);
            return;
        }
        if (type == "mcpAuth")
        {
            string server = root.TryGetProperty("server", out var sv) && sv.ValueKind == JsonValueKind.String ? sv.GetString() ?? "" : "";
            McpAuthRequested?.Invoke(tab, server);
            return;
        }
        tab.View.OnMessage(type, root);
    }

    /// <summary>Messages about columns rather than one terminal. They arrive with or without a host id.</summary>
    bool RoutePage(string type, JsonElement root)
    {
        switch (type)
        {
            case "fractions":
            {
                var fracs = root.GetProperty("fracs").EnumerateArray().Select(f => f.GetDouble()).ToList();
                var pinned = _model.Pinned;
                for (int i = 0; i < pinned.Count && i < fracs.Count; i++) pinned[i].Fraction = fracs[i];
                BuildStrips();
                LayoutChanged?.Invoke();
                return true;
            }
            case "dropSpacer":
            {
                var pinned = _model.Pinned;
                int from = root.GetProperty("index").GetInt32();
                if (pinned.Count == 0 || from < 0 || from >= pinned.Count || pinned[from].HoldsTabs) return true;
                int at = Groups.IndexOf(pinned[Math.Clamp(root.GetProperty("group").GetInt32(), 0, pinned.Count - 1)]);
                if (_model.MoveGroupTo(pinned[from], root.GetProperty("side").GetString() == "left" ? at : at + 1)) Changed();
                return true;
            }
            case "pinGroup":
            {
                if (root.TryGetProperty("index", out var pi) && pi.TryGetInt32(out int index) && index >= 0 && index < Groups.Count && _model.Pin(Groups[index]))
                    Changed();
                return true;
            }
            case "activateTab":
            {
                if (root.TryGetProperty("tab", out var t) && t.GetString() is { Length: > 0 } hostId && FindByHost(hostId) is { } tab) Activate(tab);
                return true;
            }
            case "flyoutClosed":
            {
                if (!_model.FocusPinned()) return true;
                Mark();
                SendLayout();
                LayoutChanged?.Invoke();
                FocusedGroup?.Active?.View.FocusTerminal();
                return true;
            }
            case "prRefresh":
            case "prToggleSeries":
            case "prToggleSection":
            case "focusSession":
                PrMessage?.Invoke(type, root);
                return true;
            case "listKey":
                if (root.TryGetProperty("key", out var k) && k.ValueKind == JsonValueKind.String) ListKey?.Invoke(k.GetString() ?? "");
                return true;
        }
        return false;
    }

    /// <summary>The page has (re)loaded: hand it every open tab again and lay the columns out.</summary>
    void ReopenAll()
    {
        foreach (var t in Tabs) t.View.Open();
        SendLayout();
        PageReloaded?.Invoke();
    }

    // ---------------- layout: model → strips + page ----------------

    // The stamp of the layout posted last; the page hands it back when it has drawn it.
    long _layoutAt;

    void SendLayout()
    {
        var pinned = _model.Pinned;
        var unpinned = _model.Unpinned;
        long at = _layoutAt = _browser.StampLayout();
        _browser.PostLayout(at, new
        {
            type = "layout",
            at,
            groups = pinned.Select(g => new { id = g.Active?.View.Host.Id, frac = g.Fraction, kind = Kind(g) }).ToArray(),
            focused = FocusedGroup is { } f ? pinned.IndexOf(f) : -1,
            edge = unpinned.Count > 0 ? EdgeWidth : 0,
            unpinned = unpinned.Select(g => new
            {
                index = Groups.IndexOf(g),
                kind = Kind(g),
                id = g.Active?.View.Host.Id,
                frac = g.Fraction,
                label = g.IsPrPane ? "Pull requests" : g.Active?.Title ?? "",
                tabs = g.Tabs.Select(t => new { id = t.View.Host.Id, title = t.Title }).ToArray(),
            }).ToArray(),
        });
    }

    /// <summary>Width of the deck's right-edge strip that holds unpinned columns; the strips row leaves the same gap so its columns stay over the page's.</summary>
    const int EdgeWidth = 28;

    static string Kind(DeckGroup<DeckTab> g) => g.IsPrPane ? "prs" : g.IsSpacer ? "spacer" : "tabs";

    void Mark()
    {
        for (int i = 0; i < Groups.Count; i++)
            foreach (var t in Groups[i].Tabs)
            {
                t.IsActive = t == Groups[i].Active;
                t.IsForeground = t.IsActive && i == _model.Focused;
            }
    }

    void RebuildFlat()
    {
        Tabs.Clear();
        foreach (var t in _model.AllTabs) Tabs.Add(t);
    }

    /// <summary>
    /// One strip per group. The columns are pure star shares, the same proportions the page uses for
    /// its percent widths, and each hairline sits on the first pixel of its column exactly where the
    /// page draws its divider. A pixel column of its own for the line would shift every boundary.
    /// </summary>
    void BuildStrips()
    {
        StripGrid.Children.Clear();
        StripGrid.ColumnDefinitions.Clear();
        var template = (DataTemplate)FindResource("GroupStripTemplate");
        var spacerTemplate = (DataTemplate)FindResource("SpacerStripTemplate");
        var prTemplate = (DataTemplate)FindResource("PrStripTemplate");
        var pinned = _model.Pinned;
        StripGrid.Margin = new Thickness(3, 0, 6 + (_model.Unpinned.Count > 0 ? EdgeWidth : 0), 0);
        for (int i = 0; i < pinned.Count; i++)
        {
            StripGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(Math.Max(0.05, pinned[i].Fraction), GridUnitType.Star) });
            var strip = new ContentPresenter { Content = pinned[i], ContentTemplate = pinned[i].IsPrPane ? prTemplate : pinned[i].IsSpacer ? spacerTemplate : template };
            if (i > 0) strip.Margin = new Thickness(1, 0, 0, 0);
            Grid.SetColumn(strip, i);
            StripGrid.Children.Add(strip);
        }
        for (int i = 1; i < pinned.Count; i++)
        {
            var line = new Border { Background = (Brush)FindResource("Border2Brush"), Width = 1, HorizontalAlignment = HorizontalAlignment.Left };
            Grid.SetColumn(line, i);
            StripGrid.Children.Add(line);
        }
    }

    /// <summary>The current columns, for saving; <paramref name="sessionOf"/> names the conversation each host runs now.</summary>
    public DeckLayout LayoutFor(Func<HostRecord, string> sessionOf, Func<HostRecord, bool> isLive) => _model.Snapshot(sessionOf, isLive);

    /// <summary>Rebuild the columns from a saved layout for the hosts alive now; see <see cref="DeckModel{TTab}.Restore"/>.</summary>
    public void Restore(DeckLayout layout, IReadOnlyCollection<HostRecord> hosts)
    {
        _model.Restore(layout, hosts, NewTab);
        foreach (var t in _model.AllTabs) t.View.Open();
        Changed();
        FocusedGroup?.Active?.View.FocusTerminal();
    }

    DeckTab NewTab(HostRecord host)
    {
        var view = new TerminalView(_browser, host);
        var tab = new DeckTab(view);
        view.TitleChanged += _ =>
        {
            tab.Raise(nameof(DeckTab.Title));
            tab.Raise(nameof(DeckTab.Tooltip));
            if (GroupOf(tab) is { IsUnpinned: true }) SendLayout();
        };
        view.ExitedChanged += _ => tab.Raise(nameof(DeckTab.ExitedVisibility));
        return tab;
    }

    void Changed()
    {
        RebuildFlat();
        Mark();
        BuildStrips();
        SendLayout();
        TabsChanged?.Invoke();
        LayoutChanged?.Invoke();
        Dispatcher.BeginInvoke(System.Windows.Threading.DispatcherPriority.Loaded, ScrollActiveIntoView);
    }

    /// <summary>Each column's strip scrolls so its active tab is visible, as VS Code does on switch.</summary>
    void ScrollActiveIntoView()
    {
        foreach (var border in Descendants<Border>(StripGrid))
            if (border.Name == "Tab" && border.Tag is DeckTab tab && tab.IsActive) border.BringIntoView();
    }

    static IEnumerable<T> Descendants<T>(DependencyObject root) where T : DependencyObject
    {
        int n = VisualTreeHelper.GetChildrenCount(root);
        for (int i = 0; i < n; i++)
        {
            var child = VisualTreeHelper.GetChild(root, i);
            if (child is T hit) yield return hit;
            foreach (var deeper in Descendants<T>(child)) yield return deeper;
        }
    }

    /// <summary>The wheel scrolls the strip sideways; there is nothing vertical to scroll.</summary>
    void Strip_MouseWheel(object sender, MouseWheelEventArgs e)
    {
        if (sender is not DependencyObject d) return;
        var sv = Descendants<ScrollViewer>(d).FirstOrDefault();
        if (sv == null || sv.ScrollableWidth <= 0) return;
        sv.ScrollToHorizontalOffset(sv.HorizontalOffset - e.Delta * 0.5);
        e.Handled = true;
    }

    // ---------------- model edits ----------------

    /// <summary>Open (or focus) a tab attached to <paramref name="host"/>: back where it was if it was closed here, else in the focused column.</summary>
    public DeckTab Open(HostRecord host, bool activate = true)
    {
        var existing = FindByHost(host.Id);
        if (existing != null) { if (activate) Activate(existing); return existing; }

        var tab = NewTab(host);
        _model.Add(tab, activate);
        tab.View.Open();
        Changed();
        if (activate) tab.View.FocusTerminal();
        return tab;
    }

    /// <summary>The host behind a tab was replaced by <paramref name="host"/> (a restart); see <see cref="DeckModel{TTab}.ReplaceHost"/>.</summary>
    public void ReplaceHost(string oldHostId, HostRecord host)
    {
        if (_model.ReplaceHost(oldHostId, host, NewTab) is not { } swap) { LayoutChanged?.Invoke(); return; }
        var (old, tab) = swap;
        old.View.Close();
        tab.View.Open();
        Changed();
        if (old.IsForeground) tab.View.FocusTerminal();
    }

    /// <summary>Show the tab in its column and make that column the focused one.</summary>
    public void Activate(DeckTab tab)
    {
        if (!_model.Activate(tab)) return;
        var took = System.Diagnostics.Stopwatch.StartNew();
        Changed();
        if (GroupOf(tab) is { IsUnpinned: true } g) _browser.Post(new { type = "flyout", index = Groups.IndexOf(g) });
        tab.View.FocusTerminal();
        // For the line about this switch: the app's own share of it.
        _browser.AppWorked(_layoutAt, took.ElapsedMilliseconds);
    }

    /// <summary>Move the tab into a new column to the right of its own, taking half that column's width.</summary>
    public void SplitRight(DeckTab tab)
    {
        var from = GroupOf(tab);
        if (from == null) return;
        int i = Groups.IndexOf(from);
        SplitAt(tab, i + 1, i);
    }

    /// <summary>Move the tab into a new column at <paramref name="insertAt"/>, beside the column at <paramref name="takeFrom"/>.</summary>
    void SplitAt(DeckTab tab, int insertAt, int takeFrom)
    {
        if (!_model.SplitAt(tab, insertAt, takeFrom)) return;
        Changed();
        tab.View.FocusTerminal();
    }

    /// <summary>Move the tab into <paramref name="to"/> at <paramref name="index"/> and show it there.</summary>
    void MoveTo(DeckTab tab, DeckGroup<DeckTab> to, int index)
    {
        if (!_model.MoveTo(tab, to, index)) return;
        Changed();
        tab.View.FocusTerminal();
    }

    /// <summary>Cycle the focused column through its own tabs.</summary>
    public void CycleActive(int delta)
    {
        if (_model.CycleTarget(delta) is { } next) Activate(next);
    }

    /// <summary>Detach the tab. The host keeps running; the row on the left still knows it, and reopening puts the tab back here.</summary>
    public void Close(DeckTab tab)
    {
        if (!_model.Close(tab)) return;
        tab.View.Close();
        Changed();
        FocusedGroup?.Active?.View.FocusTerminal();
    }

    public void CloseActive()
    {
        if (Active is { } tab) Close(tab);
    }

    /// <summary>Stop the session behind the tab. The tab stays so the exit is visible; close it after.</summary>
    public void Stop(DeckTab tab)
    {
        SessionRegistry.Forget(tab.View.Host.SessionId);
        tab.View.Kill();
    }

    public void ApplyTheme(bool dark)
    {
        _dark = dark;
        _browser.ApplyTheme(dark);
        PaintSurface();
    }

    public void ApplyLook()
    {
        _browser.ApplyLook();
        PaintSurface();
    }

    /// <summary>
    /// The browser stops 6 px short of the right and bottom edges so the window keeps a resize grip
    /// there, and 3 px short of the left so the list splitter's handle has something to grab (a child
    /// window swallows the hit-test). Those bands are painted as terminal surface so they read as
    /// padding, not as a border.
    /// </summary>
    void PaintSurface() => Body.Background = DeckBrowser.SurfaceBrush(_dark);

    public void FocusActive() => _browser.FocusPage();

    // ---------------- strip interaction ----------------

    static DeckTab? TabOf(object sender) => sender is FrameworkElement { Tag: DeckTab tab } ? tab : null;
    static DeckGroup<DeckTab>? GroupOfStrip(object sender) => sender is FrameworkElement { DataContext: DeckGroup<DeckTab> g } ? g : null;

    void Tab_MouseLeftButtonDown(object sender, MouseButtonEventArgs e)
    {
        var tab = TabOf(sender);
        if (tab == null) return;
        Activate(tab);
        _dragStart = e.GetPosition(this);
        _dragCandidate = tab;
    }

    void Tab_MouseMove(object sender, MouseEventArgs e)
    {
        if (_dragCandidate == null || e.LeftButton != MouseButtonState.Pressed) return;
        var d = e.GetPosition(this) - _dragStart;
        if (Math.Abs(d.X) < SystemParameters.MinimumHorizontalDragDistance && Math.Abs(d.Y) < SystemParameters.MinimumVerticalDragDistance) return;
        var tab = _dragCandidate;
        _dragCandidate = null;
        var data = new DataObject(typeof(DeckTab), tab);
        data.SetText("sessiondeck-tab:" + tab.View.Host.Id);
        DragDrop.DoDragDrop((DependencyObject)sender, data, DragDropEffects.Move);
    }

    void Tab_MouseDown(object sender, MouseButtonEventArgs e)
    {
        if (e.ChangedButton == MouseButton.Middle && TabOf(sender) is { } tab) Close(tab);
    }

    /// <summary>Drop on a tab: land before or after it, in that tab's column. A spacer lands beside the column.</summary>
    void Tab_Drop(object sender, DragEventArgs e)
    {
        if (TabOf(sender) is not { } target || GroupOf(target) is not { } group) return;
        if (e.Data.GetData(typeof(DeckGroup<DeckTab>)) is DeckGroup<DeckTab> spacer)
        {
            DropSpacerOn(spacer, group, RightHalf(sender, e));
            e.Handled = true;
            return;
        }
        if (e.Data.GetData(typeof(DeckTab)) is not DeckTab dragged) return;
        int to = group.Tabs.IndexOf(target);
        bool after = sender is FrameworkElement fe && e.GetPosition(fe).X > fe.ActualWidth / 2;
        if (GroupOf(dragged) == group)
        {
            int from = group.Tabs.IndexOf(dragged);
            if (after && to < from) to++;
            else if (!after && to > from) to--;
        }
        else if (after) to++;
        MoveTo(dragged, group, to);
        e.Handled = true;
    }

    void Strip_DragOver(object sender, DragEventArgs e)
    {
        e.Effects = e.Data.GetDataPresent(typeof(DeckTab)) || e.Data.GetDataPresent(typeof(DeckGroup<DeckTab>)) ? DragDropEffects.Move : DragDropEffects.None;
        e.Handled = true;
    }

    /// <summary>Drop on a strip's empty space: a tab joins that column at the end, a spacer lands beside the column.</summary>
    void Strip_Drop(object sender, DragEventArgs e)
    {
        if (GroupOfStrip(sender) is { } group)
        {
            if (e.Data.GetData(typeof(DeckGroup<DeckTab>)) is DeckGroup<DeckTab> spacer) DropSpacerOn(spacer, group, RightHalf(sender, e));
            else if (e.Data.GetData(typeof(DeckTab)) is DeckTab dragged) MoveTo(dragged, group, group.Tabs.Count);
        }
        e.Handled = true;
    }

    void CloseTab_Click(object sender, RoutedEventArgs e)
    {
        if (TabOf(sender) is { } tab) Close(tab);
        e.Handled = true;
    }

    /// <summary>Tabs only; every session keeps running.</summary>
    void CloseOthersMenu_Click(object sender, RoutedEventArgs e) { if (TabOf(sender) is { } keep) foreach (var t in Tabs.Where(t => t != keep).ToList()) Close(t); }
    void CloseAllMenu_Click(object sender, RoutedEventArgs e) { foreach (var t in Tabs.ToList()) Close(t); }
    void StopMenu_Click(object sender, RoutedEventArgs e) { if (TabOf(sender) is { } tab) { Stop(tab); Close(tab); } }
    void RestartMenu_Click(object sender, RoutedEventArgs e) { if (TabOf(sender) is { } tab) RestartRequested?.Invoke(tab); }
    void SplitMenu_Click(object sender, RoutedEventArgs e) { if (TabOf(sender) is { } tab) SplitRight(tab); }

    // ---------------- spacer columns ----------------

    static DeckGroup<DeckTab>? GroupTag(object sender) => sender is FrameworkElement { Tag: DeckGroup<DeckTab> g } ? g : null;

    /// <summary>From a column's "+" menu (Tag = the column) or a tab's menu (Tag = the tab): a spacer beside that column.</summary>
    void AddSpacerBeside(object sender, int offset)
    {
        var beside = GroupTag(sender) ?? (TabOf(sender) is { } tab ? GroupOf(tab) : null);
        int at = beside != null && Groups.Contains(beside) ? Groups.IndexOf(beside) + offset : Groups.Count;
        _model.AddSpacer(at);
        Changed();
    }

    void AddSpacerMenu_Click(object sender, RoutedEventArgs e) => AddSpacerBeside(sender, 1);
    void AddSpacerLeftMenu_Click(object sender, RoutedEventArgs e) => AddSpacerBeside(sender, 0);

    void SpacerMoveLeft_Click(object sender, RoutedEventArgs e) { if (GroupTag(sender) is { } g && _model.MoveGroup(g, -1)) Changed(); }
    void SpacerMoveRight_Click(object sender, RoutedEventArgs e) { if (GroupTag(sender) is { } g && _model.MoveGroup(g, 1)) Changed(); }
    void SpacerRemove_Click(object sender, RoutedEventArgs e) { if (GroupTag(sender) is { } g && _model.RemoveSpacer(g)) { Changed(); FocusedGroup?.Active?.View.FocusTerminal(); } }

    void ShowPrPaneItem(ContextMenu menu)
    {
        foreach (var item in menu.Items.OfType<MenuItem>().Where(m => m.Uid == "AddPrPane"))
            item.Visibility = _model.PrPane == null ? Visibility.Visible : Visibility.Collapsed;
    }

    void AddPrPaneMenu_Click(object sender, RoutedEventArgs e)
    {
        var beside = GroupTag(sender);
        int at = beside != null && Groups.Contains(beside) ? Groups.IndexOf(beside) + 1 : Groups.Count;
        if (_model.AddPrPane(at) != null) Changed();
    }

    void PrRemoveMenu_Click(object sender, RoutedEventArgs e)
    {
        if (!_model.RemovePrPane()) return;
        Changed();
        FocusedGroup?.Active?.View.FocusTerminal();
    }

    void PrRefreshMenu_Click(object sender, RoutedEventArgs e) => PrMessage?.Invoke("prRefresh", default);

    /// <summary>From a column's menus (Tag = the column) or a tab's menu (Tag = the tab): hide that column to the right edge.</summary>
    void UnpinMenu_Click(object sender, RoutedEventArgs e)
    {
        var group = GroupTag(sender) ?? (TabOf(sender) is { } tab ? GroupOf(tab) : null);
        if (group == null || !_model.Unpin(group)) return;
        Changed();
        FocusedGroup?.Active?.View.FocusTerminal();
    }

    /// <summary>A tab dropped on the PR strip opens a column on that side of it; a column dropped there lands on that side.</summary>
    void PrStrip_Drop(object sender, DragEventArgs e)
    {
        if (GroupOfStrip(sender) is { IsPrPane: true } pr && Groups.Contains(pr))
        {
            bool after = RightHalf(sender, e);
            if (e.Data.GetData(typeof(DeckGroup<DeckTab>)) is DeckGroup<DeckTab> column) DropSpacerOn(column, pr, after);
            else if (e.Data.GetData(typeof(DeckTab)) is DeckTab dragged) SplitAt(dragged, Groups.IndexOf(pr) + (after ? 1 : 0), Groups.IndexOf(pr));
        }
        e.Handled = true;
    }

    const string SpacerDragPrefix = "sessiondeck-spacer:";
    Point _spacerDragStart;
    DeckGroup<DeckTab>? _spacerDragCandidate;

    void Spacer_MouseLeftButtonDown(object sender, MouseButtonEventArgs e)
    {
        _spacerDragCandidate = GroupTag(sender);
        _spacerDragStart = e.GetPosition(this);
    }

    /// <summary>Drag the spacer's strip: the page and the other strips both accept it, by index.</summary>
    void Spacer_MouseMove(object sender, MouseEventArgs e)
    {
        if (_spacerDragCandidate == null || e.LeftButton != MouseButtonState.Pressed) return;
        var d = e.GetPosition(this) - _spacerDragStart;
        if (Math.Abs(d.X) < SystemParameters.MinimumHorizontalDragDistance && Math.Abs(d.Y) < SystemParameters.MinimumVerticalDragDistance) return;
        var g = _spacerDragCandidate;
        _spacerDragCandidate = null;
        if (!Groups.Contains(g)) return;
        var data = new DataObject(typeof(DeckGroup<DeckTab>), g);
        data.SetText(SpacerDragPrefix + _model.Pinned.IndexOf(g));
        DragDrop.DoDragDrop((DependencyObject)sender, data, DragDropEffects.Move);
    }

    /// <summary>A spacer dropped on a column lands on whichever side of it the pointer is.</summary>
    void DropSpacerOn(DeckGroup<DeckTab> spacer, DeckGroup<DeckTab> target, bool after)
    {
        if (!Groups.Contains(spacer) || !Groups.Contains(target)) return;
        if (_model.MoveGroupTo(spacer, Groups.IndexOf(target) + (after ? 1 : 0))) Changed();
    }

    static bool RightHalf(object sender, DragEventArgs e) => sender is FrameworkElement fe && e.GetPosition(fe).X > fe.ActualWidth / 2;
    void CopyIdMenu_Click(object sender, RoutedEventArgs e) { if (TabOf(sender) is { } tab) TrySetClipboard(tab.View.Host.SessionId); }
    void CopyCwdMenu_Click(object sender, RoutedEventArgs e) { if (TabOf(sender) is { } tab) TrySetClipboard(tab.View.Host.Cwd); }

    static void TrySetClipboard(string text)
    {
        try { Clipboard.SetText(text); } catch { }
    }
}

using Xunit;

namespace SessionDeck.Tests;

public class DwmDiagnosticsTests
{
    [Theory]
    [InlineData("1")]
    [InlineData("true")]
    [InlineData("TRUE")]
    [InlineData("yes")]
    [InlineData("on")]
    public void Diagnostic_switch_accepts_explicit_true_values(string value) =>
        Assert.True(DwmDiagnosticOptions.IsEnabled(value));

    [Theory]
    [InlineData(null)]
    [InlineData("")]
    [InlineData("0")]
    [InlineData("false")]
    [InlineData("anything-else")]
    public void Diagnostic_switch_defaults_off(string? value) =>
        Assert.False(DwmDiagnosticOptions.IsEnabled(value));

    [Fact]
    public void Healthy_short_spikes_do_not_trip_the_guard()
    {
        double[] core = [3, 8, 29, 4, 7, 18, 3, 5];
        double[] working = [152, 153, 157, 155, 154, 156, 155, 154];
        Assert.False(DwmDiagnostics.GuardWouldTripForTests(core, working, 152));
    }

    [Fact]
    public void Broken_sustained_one_core_signature_trips_the_guard()
    {
        double[] core = [88, 92, 97, 91, 95];
        double[] working = [175, 190, 220, 260, 290];
        Assert.True(DwmDiagnostics.GuardWouldTripForTests(core, working, 152));
    }

    [Fact]
    public void Broken_resident_growth_trips_even_before_cpu_window_fills()
    {
        double[] core = [12, 14, 15];
        double[] working = [340, 360, 370];
        Assert.True(DwmDiagnostics.GuardWouldTripForTests(core, working, 152));
    }

    [Fact]
    public void Defaults_disable_backdrop_and_transparency()
    {
        var s = new Settings();
        Assert.Equal("None", s.WindowBackdrop);
        Assert.Equal(100, s.TerminalOpacity);
    }

    [Fact]
    public void Terminal_surface_brush_stays_opaque_even_when_saved_opacity_is_below_100()
    {
        DeckBrowser.UseSettings(new Settings { TerminalOpacity = 50, TerminalScheme = "Campbell" });
        try
        {
            var brush = Assert.IsType<System.Windows.Media.SolidColorBrush>(DeckBrowser.SurfaceBrush(dark: true));
            Assert.Equal(255, brush.Color.A);
        }
        finally
        {
            DeckBrowser.UseSettings(new Settings());
        }
    }

    [Theory]
    [InlineData(null, System.Windows.Interop.RenderMode.SoftwareOnly)]
    [InlineData("", System.Windows.Interop.RenderMode.SoftwareOnly)]
    [InlineData("0", System.Windows.Interop.RenderMode.SoftwareOnly)]
    [InlineData("false", System.Windows.Interop.RenderMode.SoftwareOnly)]
    [InlineData("1", System.Windows.Interop.RenderMode.Default)]
    [InlineData("true", System.Windows.Interop.RenderMode.Default)]
    public void Wpf_render_mode_defaults_to_software_unless_hardware_is_explicitly_enabled(
        string? envValue, System.Windows.Interop.RenderMode expected) =>
        Assert.Equal(expected, Program.ResolveWpfRenderMode(envValue));

    [Fact]
    public void Grouped_sessions_grid_virtualizes_rows_and_preserves_star_column_width()
    {
        var ungrouped = MeasureGroupedGrid(virtualizeWhenGrouping: false, withGroupRowsPresenter: true);
        var virtualized = MeasureGroupedGrid(virtualizeWhenGrouping: true, withGroupRowsPresenter: true);

        Assert.Null(ungrouped.Failure);
        Assert.Null(virtualized.Failure);
        Assert.Equal(85, ungrouped.RealizedRows);
        Assert.True(ungrouped.StarWidth > 250,
            $"Control failed: starWidth={ungrouped.StarWidth}, rows={ungrouped.RealizedRows}");
        Assert.True(virtualized.StarWidth > 250,
            $"Virtualized star collapsed: starWidth={virtualized.StarWidth}, rows={virtualized.RealizedRows}, scrolledRows={virtualized.ScrolledRealizedRows}, controlStarWidth={ungrouped.StarWidth}, controlRows={ungrouped.RealizedRows}");
        Assert.InRange(Math.Abs(virtualized.StarWidth - ungrouped.StarWidth), 0, 2);
        Assert.InRange(virtualized.RealizedRows, 1, 30);
        Assert.InRange(virtualized.ScrolledRealizedRows, 1, 40);
    }

    static (Exception? Failure, int RealizedRows, int ScrolledRealizedRows, double StarWidth) MeasureGroupedGrid(
        bool virtualizeWhenGrouping, bool withGroupRowsPresenter)
    {
        Exception? failure = null;
        int realizedRows = -1;
        double starWidth = -1;
        int scrolledRealizedRows = -1;

        var thread = new System.Threading.Thread(() =>
        {
            System.Windows.Interop.HwndSource? source = null;
            try
            {
                var items = Enumerable.Range(0, 85)
                    .Select(i => new { Group = i < 25 ? "Claude" : i < 55 ? "Codex" : "AGY", Name = $"Session {i}" })
                    .ToList();
                var view = System.Windows.Data.CollectionViewSource.GetDefaultView(items);
                view.GroupDescriptions.Add(new System.Windows.Data.PropertyGroupDescription("Group"));

                var grid = new System.Windows.Controls.DataGrid
                {
                    Width = 420,
                    Height = 500,
                    AutoGenerateColumns = false,
                    IsReadOnly = true,
                    RowHeight = 46,
                    ColumnHeaderHeight = 34,
                    EnableRowVirtualization = true,
                };
                System.Windows.Controls.VirtualizingPanel.SetIsVirtualizing(grid, true);
                System.Windows.Controls.VirtualizingPanel.SetIsVirtualizingWhenGrouping(grid, virtualizeWhenGrouping);
                System.Windows.Controls.VirtualizingPanel.SetVirtualizationMode(grid, System.Windows.Controls.VirtualizationMode.Recycling);
                System.Windows.Controls.VirtualizingPanel.SetScrollUnit(grid, System.Windows.Controls.ScrollUnit.Pixel);

                var groupStyle = new System.Windows.Controls.GroupStyle();
                if (withGroupRowsPresenter)
                {
                    groupStyle.Panel = new System.Windows.Controls.ItemsPanelTemplate(
                        new System.Windows.FrameworkElementFactory(typeof(System.Windows.Controls.Primitives.DataGridRowsPresenter)));
                }
                var containerStyle = new System.Windows.Style(typeof(System.Windows.Controls.GroupItem));
                var stackFactory = new System.Windows.FrameworkElementFactory(typeof(System.Windows.Controls.StackPanel));
                var headerFactory = new System.Windows.FrameworkElementFactory(typeof(System.Windows.Controls.Border));
                headerFactory.SetValue(System.Windows.FrameworkElement.HeightProperty, 30.0);
                stackFactory.AppendChild(headerFactory);
                stackFactory.AppendChild(new System.Windows.FrameworkElementFactory(typeof(System.Windows.Controls.ItemsPresenter)));
                containerStyle.Setters.Add(new System.Windows.Setter(
                    System.Windows.Controls.Control.TemplateProperty,
                    new System.Windows.Controls.ControlTemplate(typeof(System.Windows.Controls.GroupItem)) { VisualTree = stackFactory }));
                groupStyle.ContainerStyle = containerStyle;
                grid.GroupStyle.Add(groupStyle);

                var colGlyph = new System.Windows.Controls.DataGridTextColumn
                {
                    Width = new System.Windows.Controls.DataGridLength(40),
                    Binding = new System.Windows.Data.Binding("Group")
                };
                var colSession = new System.Windows.Controls.DataGridTextColumn
                {
                    Width = new System.Windows.Controls.DataGridLength(1, System.Windows.Controls.DataGridLengthUnitType.Star),
                    Binding = new System.Windows.Data.Binding("Name")
                };
                grid.Columns.Add(colGlyph);
                grid.Columns.Add(colSession);
                grid.ItemsSource = view;

                var parameters = new System.Windows.Interop.HwndSourceParameters("sd-grid-test")
                {
                    Width = 420,
                    Height = 500,
                    WindowStyle = 0, // hidden non-visible host; never opens a desktop window
                };
                source = new System.Windows.Interop.HwndSource(parameters) { RootVisual = grid };
                FlushDispatcher();
                grid.Measure(new System.Windows.Size(420, 500));
                grid.Arrange(new System.Windows.Rect(0, 0, 420, 500));
                grid.UpdateLayout();
                FlushDispatcher();

                realizedRows = CountVisualDescendants<System.Windows.Controls.DataGridRow>(grid);
                starWidth = colSession.ActualWidth;

                var scroller = FindVisualDescendant<System.Windows.Controls.ScrollViewer>(grid);
                if (scroller != null)
                {
                    scroller.ScrollToVerticalOffset(1500);
                    grid.UpdateLayout();
                    FlushDispatcher();
                    scrolledRealizedRows = CountVisualDescendants<System.Windows.Controls.DataGridRow>(grid);
                }
            }
            catch (Exception ex)
            {
                failure = ex;
            }
            finally
            {
                source?.Dispose();
                System.Windows.Threading.Dispatcher.CurrentDispatcher.InvokeShutdown();
            }
        });
        thread.SetApartmentState(System.Threading.ApartmentState.STA);
        thread.Start();
        thread.Join();

        return (failure, realizedRows, scrolledRealizedRows, starWidth);
    }

    static void FlushDispatcher()
    {
        var frame = new System.Windows.Threading.DispatcherFrame();
        System.Windows.Threading.Dispatcher.CurrentDispatcher.BeginInvoke(
            System.Windows.Threading.DispatcherPriority.ContextIdle,
            new Action(() => frame.Continue = false));
        System.Windows.Threading.Dispatcher.PushFrame(frame);
    }

    static int CountVisualDescendants<T>(System.Windows.DependencyObject root) where T : System.Windows.DependencyObject
    {
        int total = 0;
        int children = System.Windows.Media.VisualTreeHelper.GetChildrenCount(root);
        for (int i = 0; i < children; i++)
        {
            var child = System.Windows.Media.VisualTreeHelper.GetChild(root, i);
            if (child is T) total++;
            total += CountVisualDescendants<T>(child);
        }
        return total;
    }

    static T? FindVisualDescendant<T>(System.Windows.DependencyObject root) where T : System.Windows.DependencyObject
    {
        int children = System.Windows.Media.VisualTreeHelper.GetChildrenCount(root);
        for (int i = 0; i < children; i++)
        {
            var child = System.Windows.Media.VisualTreeHelper.GetChild(root, i);
            if (child is T match) return match;
            var nested = FindVisualDescendant<T>(child);
            if (nested != null) return nested;
        }
        return null;
    }
}

// Framework WPF presents interactive setup and explicit restart progress. The uninstaller and
// installer share this view and the same transaction in Setup.cs.
using System;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows;
using System.Windows.Automation;
using System.Windows.Controls;
using System.Windows.Controls.Primitives;
using System.Windows.Input;
using System.Windows.Interop;
using System.Windows.Markup;
using System.Windows.Media;
using System.Windows.Shapes;
using Microsoft.Win32;

static partial class Setup
{
    sealed class SetupWindow : Window
    {
        readonly SetupText text = new SetupText();
        readonly StackPanel body = new StackPanel();
        readonly TextBlock license = new TextBlock { FontSize = 12, VerticalAlignment = VerticalAlignment.Center, Margin = new Thickness(8,0,12,0) };
        readonly WrapPanel actions = new WrapPanel { HorizontalAlignment = HorizontalAlignment.Right };
        readonly ScrollViewer scroll = new ScrollViewer {
            VerticalScrollBarVisibility = ScrollBarVisibility.Auto, Focusable = false
        };
        bool dark, running, advanced, configure, openSettings, missingRuntime, updating, initialized;
        int result = 2;
        Receipt prior;
        string mode, error, phase, notice;
        Button cancel;
        ProgressBar bar;
        TextBlock operation, percent;
        string stage = "Checking";

        [DllImport("dwmapi.dll")]
        static extern int DwmSetWindowAttribute(IntPtr window, int attribute, ref int enabled, int size);

        public SetupWindow()
        {
            dark = Object.Equals(Registry.GetValue(
                @"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
                "AppsUseLightTheme", 1), 0);
            using (var stream = Self.GetManifestResourceStream("styles"))
                Resources = (ResourceDictionary)XamlReader.Load(stream);
            FontFamily = new FontFamily("Segoe UI");
            UseLayoutRounding = true;
            TextOptions.SetTextFormattingMode(this, TextFormattingMode.Display);
            WindowStartupLocation = WindowStartupLocation.CenterScreen;
            ResizeMode = ResizeMode.CanMinimize;
            SizeToContent = SizeToContent.Height;
            Width = Math.Min(630, SystemParameters.WorkArea.Width - 16);
            MaxHeight = SystemParameters.WorkArea.Height - 16;
            KeyboardNavigation.SetTabNavigation(this, KeyboardNavigationMode.Cycle);
            var layout = new DockPanel();
            layout.SetResourceReference(Panel.BackgroundProperty, "Base");
            var footer = new Border {
                BorderThickness = new Thickness(0,1,0,0), Padding = new Thickness(24,12,24,12), Child = new DockPanel { Children = { license, actions } }
            };
            footer.SetResourceReference(Border.BorderBrushProperty, "Line");
            footer.SetResourceReference(Border.BackgroundProperty, "Card");
            DockPanel.SetDock(footer, Dock.Bottom);
            KeyboardNavigation.SetTabIndex(footer, 1);
            layout.Children.Add(footer);
            scroll.Content = body;
            body.Margin = new Thickness(32,26,32,20);
            layout.Children.Add(scroll);
            Content = layout;
            SourceInitialized += delegate { Palette(); };
            SizeChanged += delegate {
                var area = SystemParameters.WorkArea;
                if (IsLoaded && !Double.IsNaN(Top))
                    Top = Math.Max(area.Top, Math.Min(Top, area.Bottom - ActualHeight - 8));
            };
            KeyboardNavigation.SetTabNavigation(body, KeyboardNavigationMode.Local);
            KeyboardNavigation.SetTabIndex(body, 0);
            Closing += (s,e) => { if (running) { e.Cancel = true; CancelWork(); } };
            PreviewKeyDown += (s,e) => {
                if (e.Key == Key.Escape) { e.Handled = true; Close(); }
            };
            Palette();
        }

        void Palette()
        {
            bool hc = SystemParameters.HighContrast;
            Action<string,string,string,Brush> set = (key,night,day,system) =>
                Resources[key] = hc ? system : (Brush)new BrushConverter().ConvertFromString(dark ? night : day);
            set("Base", "#131621", "#F8F9FD", SystemColors.WindowBrush);
            set("Text", "#F3F5FC", "#171F34", SystemColors.WindowTextBrush);
            set("Muted", "#ADB6CD", "#505E78", SystemColors.WindowTextBrush);
            set("Card", "#1C202E", "#FFFFFF", SystemColors.WindowBrush);
            set("Line", "#343B50", "#D7DDEB", SystemColors.WindowTextBrush);
            set("Hover", "#293653", "#DEE9FF", SystemColors.WindowBrush);
            set("Pressed", "#35486B", "#CEDFFA", SystemColors.WindowBrush);
            set("Selected", "#202F4B", "#EBF2FF", SystemColors.WindowBrush);
            set("Accent", "#87AFFF", "#235AC8", SystemColors.HighlightBrush);
            set("AccentHover", "#AAC7FF", "#164DB6", SystemColors.HighlightBrush);
            set("AccentPressed", "#729AEE", "#133F94", SystemColors.HighlightBrush);
            set("OnAccent", "#0B1935", "#FFFFFF", SystemColors.HighlightTextBrush);
            set("DangerBrush", "#FF9A9F", "#BD3046", SystemColors.HighlightBrush);
            set("OnDanger", "#391219", "#FFFFFF", SystemColors.HighlightTextBrush);
            set("Focus", "#C2DAFF", "#0A388D", SystemColors.WindowTextBrush);
            set("Success", "#53E5C4", "#007668", SystemColors.WindowTextBrush);
            Background = ColorOf("Base");
            Foreground = ColorOf("Text");
            var hwnd = new WindowInteropHelper(this).Handle;
            int value = dark && !hc ? 1 : 0;
            if (hwnd != IntPtr.Zero) DwmSetWindowAttribute(hwnd, 20, ref value, 4);
        }

        Brush ColorOf(string key) { return (Brush)Resources[key]; }

        TextBlock Label(string value, double size = 14, string color = "Text", bool bold = false)
        {
            return new TextBlock { Text = value, FontSize = size, Foreground = ColorOf(color),
                TextWrapping = TextWrapping.Wrap, VerticalAlignment = VerticalAlignment.Center,
                FontWeight = bold ? FontWeights.SemiBold : FontWeights.Normal };
        }

        static T Named<T>(T control, string key, string name) where T : FrameworkElement
        {
            AutomationProperties.SetAutomationId(control, key);
            AutomationProperties.SetName(control, name);
            return control;
        }

        Button ActionButton(string key, string style, Action click, object content = null)
        {
            var b = Named(new Button { Content = content ?? text[key], Style = (Style)Resources[style],
                Margin = new Thickness(5,4,5,4), ToolTip = text[key] }, key, text[key]);
            b.Click += delegate { click(); };
            return b;
        }

        Button Footer(string key, string style, Action click)
        {
            var button = ActionButton(key, style, click);
            button.IsDefault = style == "Primary";
            button.MinWidth = style == "Quiet" ? 84 : 126;
            actions.Children.Add(button);
            return button;
        }

        static StackPanel Row(params UIElement[] elements)
        {
            var row = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };
            foreach (var e in elements) row.Children.Add(e);
            return row;
        }

        static Viewbox Glyph(string geometry, Brush brush, int size)
        {
            var canvas = new Canvas { Width = 24, Height = 24 };
            canvas.Children.Add(new System.Windows.Shapes.Path {
                Data = Geometry.Parse(geometry), Stroke = brush, StrokeThickness = 1.8,
                StrokeStartLineCap = PenLineCap.Round, StrokeEndLineCap = PenLineCap.Round, StrokeLineJoin = PenLineJoin.Round
            });
            return new Viewbox { Width = size, Height = size, Child = canvas, HorizontalAlignment = HorizontalAlignment.Left };
        }

        // Exact logo paths from packaging/assets/Koma.svg.
        static Viewbox Logo()
        {
            var canvas = new Canvas { Width = 240, Height = 240 };
            var ink = new SolidColorBrush(Color.FromRgb(25,39,67));
            canvas.Children.Add(new Rectangle { Width = 240, Height = 240, RadiusX = 56, RadiusY = 56, Fill = ink });
            foreach (var path in new[] {
                new System.Windows.Shapes.Path { Data = Geometry.Parse("M56 52H88V106L146 52H192L112 128L192 204H146L88 150V204H56Z"),
                    Fill = new SolidColorBrush(Color.FromRgb(243,246,255)) },
                new System.Windows.Shapes.Path { Data = Geometry.Parse("M151 94L211 128L151 162Z"),
                    Fill = new SolidColorBrush(Color.FromRgb(83,229,196)) }
            }) { path.RenderTransform = new TranslateTransform(-8,-8); canvas.Children.Add(path); }
            return new Viewbox { Width = 68, Height = 68, Child = canvas, Margin = new Thickness(0,0,18,0) };
        }

        void Header()
        {
            Title = text["Setup"];
            license.Text = text["License"];
            license.Foreground = ColorOf("Muted");
            license.Visibility = Width < 560 ? Visibility.Collapsed : Visibility.Visible;
            Language = XmlLanguage.GetLanguage(text.Russian ? "ru-RU" : "en-US");
            var header = new DockPanel { Margin = new Thickness(0,0,0,24) };
            header.Children.Add(Logo());
            var language = ActionButton("Language", "Quiet", () => { text.Russian = !text.Russian; Draw(); },
                text.Russian ? "EN" : "RU");
            var controls = Row(language);
            if (!SystemParameters.HighContrast)
                controls.Children.Add(ActionButton("Theme", "Quiet", () => { dark = !dark; Palette(); Draw(); },
                    Glyph(dark ? "M12 2V4M12 20V22M2 12H4M20 12H22M5 5L6.5 6.5M17.5 17.5L19 19M5 19L6.5 17.5M17.5 6.5L19 5M17 12A5 5 0 1 1 7 12A5 5 0 1 1 17 12"
                        : "M21 14A9 9 0 1 1 10 3A8 8 0 0 0 21 14Z", ColorOf("Muted"), 19)));
            controls.VerticalAlignment = VerticalAlignment.Top;
            DockPanel.SetDock(controls, Dock.Right);
            header.Children.Add(controls);
            var name = new StackPanel();
            var pill = new Border { CornerRadius = new CornerRadius(6), Background = ColorOf("Selected"),
                Margin = new Thickness(12,5,0,0), VerticalAlignment = VerticalAlignment.Center,
                Padding = new Thickness(8,3,8,3), Child = Label(remove && prior != null ? prior.version : Version, 13, "Accent", true) };
            name.Children.Add(Row(Label("Koma", 32, "Text", true), pill));
            name.Children.Add(Label(text["Product"], 15, "Muted"));
            header.Children.Add(name);
            body.Children.Add(header);
        }

        CheckBox Choice(string key, bool selected, Action<bool> change, string icon = null)
        {
            var item = Named(new CheckBox { Style = (Style)Resources[icon == null ? "Option" : "Tile"],
                IsChecked = selected, Content = Label(text[key], 14) }, key, text[key]);
            if (icon != null)
            {
                var title = Label(text[key], 15, "Text", true);
                title.Margin = new Thickness(0,12,0,0);
                item.Content = new StackPanel { Children = { Glyph(icon, ColorOf("Accent"), 26), title } };
                item.Margin = new Thickness(6,4,6,4);
            }
            item.Checked += delegate { change(true); };
            item.Unchecked += delegate { change(false); };
            return item;
        }

        void Options()
        {
            bool fresh = prior == null;
            if (!fresh || remove)
            {
                body.Children.Add(Label(text[mode+"Title"], 22, "Text", true));
                if (!remove && prior.version != Version)
                    body.Children.Add(Label(prior.version+"   →   "+Version, 15, "Accent", true));
                var note = Label(text[remove ? "RemoveNote" : "Preserve"], 15, "Muted");
                note.Margin = new Thickness(0,8,0,18);
                body.Children.Add(note);
            }
            if (!remove)
            {
                body.Children.Add(Label(text["Register"], 16, "Text", true));
                var tiles = new UniformGrid { Rows = 1, Columns = 3, Margin = new Thickness(-6,8,-6,12) };
                var picture = Choice("Images", images, v => images = v,
                    "M5 3H19Q21 3 21 5V19Q21 21 19 21H5Q3 21 3 19V5Q3 3 5 3ZM3 17L9 11L13 15L16 12L21 17M17 8A1.5 1.5 0 1 1 14 8A1.5 1.5 0 1 1 17 8");
                var music = Choice("Audio", audio, v => audio = v,
                    "M9 17V6L20 3V14M9 17A3 3 0 1 1 3 17A3 3 0 1 1 9 17M20 14A3 3 0 1 1 14 14A3 3 0 1 1 20 14");
                var movie = Choice("Video", video, v => video = v,
                    "M5 4H19Q22 4 22 7V17Q22 20 19 20H5Q2 20 2 17V7Q2 4 5 4ZM10 8L16 12L10 16Z");
                picture.IsEnabled = fresh || !prior.images;
                music.IsEnabled = fresh || !prior.audio;
                movie.IsEnabled = fresh || !prior.video;
                tiles.Children.Add(picture);
                tiles.Children.Add(music);
                tiles.Children.Add(movie);
                body.Children.Add(tiles);

                var shortcut = Choice("Desktop", desktop, v => desktop = v);
                shortcut.IsEnabled = fresh || !prior.desktop;
                var defaults = Choice("Configure", configure, v => configure = v);
                var hint = Label(text["Consent"], 13, "Muted");
                hint.Margin = new Thickness(39,0,10,12);
                body.Children.Add(new Border {
                    Padding = new Thickness(8,6,8,0), Background = ColorOf("Card"), CornerRadius = new CornerRadius(12),
                    Child = new StackPanel { Children = { shortcut, defaults, hint } }
                });
            }

            var disclosure = ActionButton("Advanced","Quiet", () => {
                advanced = !advanced;
                Draw();
            }, Row(Label(text["Advanced"]+"  ", 14, "Text", true),
                Glyph(advanced ? "M6 15L12 9L18 15" : "M6 9L12 15L18 9", ColorOf("Muted"), 16)));
            disclosure.HorizontalAlignment = HorizontalAlignment.Left;
            disclosure.Margin = new Thickness(-10,9,0,4);
            body.Children.Add(disclosure);
            if (advanced)
            {
                body.Children.Add(Label(text["Location"], 13, "Muted", true));
                body.Children.Add(Label(target, 14));
                if (!remove)
                {
                    var setting = Choice("Settings", openSettings, v => openSettings = v);
                    setting.Margin = new Thickness(-8,6,0,0);
                    body.Children.Add(setting);
                }
            }
            if (!remove)
            {
                var info = new DockPanel { Margin = new Thickness(0,9,0,0) };
                var shield = Glyph("M12 2L20 5V11Q20 18 12 22Q4 18 4 11V5ZM8.5 11.5L11 14L16 9", ColorOf("Success"), 18);
                shield.Margin = new Thickness(0,1,9,0);
                shield.VerticalAlignment = VerticalAlignment.Top;
                info.Children.Add(shield);
                info.Children.Add(Label(text["Updates"], 13, "Muted"));
                body.Children.Add(info);
            }
            Footer("Cancel", "Quiet", Close);
            Footer(mode, remove ? "Danger" : "Primary", Start);
        }

        void Progress()
        {
            if (restart && updating) body.Children.Add(Label(text["Restarting"],15,"Muted"));
            operation = Label(text[phase], 18, "Text", true);
            percent = Label("", 15, "Accent", true);
            var line = new DockPanel { Margin = new Thickness(0,20,0,14) };
            DockPanel.SetDock(percent,Dock.Right);
            line.Children.Add(percent);
            line.Children.Add(operation);
            body.Children.Add(line);
            bar = new ProgressBar { Height = 7, Maximum = 100, IsIndeterminate = true,
                BorderThickness = new Thickness(0), Foreground = ColorOf("Accent"),
                Background = ColorOf("Line"), Margin = new Thickness(0,0,0,28) };
            body.Children.Add(bar);
            cancel = Footer("Cancel", "Secondary", CancelWork);
            UpdateProgress(phase, progress);
        }

        int progress = -1;
        void UpdateProgress(string key, int value)
        {
            phase = key;
            progress = value;
            if (stage != "Progress") return;
            operation.Text = text[phase];
            AutomationProperties.SetName(bar, operation.Text);
            bar.IsIndeterminate = value < 0;
            bar.Value = Math.Max(value, 0);
            percent.Text = value < 0 ? "" : value+"%";
            cancel.IsEnabled = work.Cancellable;
        }

        void Result()
        {
            bool success = stage == "Complete";
            bool stopped = stage == "Cancelled";
            string title = success ? (remove ? "Removed" : "Ready") : stopped ? "Cancelled" : "Failed";
            string color = success ? "Success" : stopped ? "Muted" : "DangerBrush";
            var symbol = Glyph(success ? "M4 13L9 18L20 6" : stopped ? "M6 6L18 18M6 18L18 6" : "M12 5V13M12 18V19",
                               ColorOf(color), 26);
            body.Children.Add(Row(new Border { Background = ColorOf("Card"), CornerRadius = new CornerRadius(22),
                Padding = new Thickness(9), Child = symbol, Margin = new Thickness(0,0,12,0) }, Label(text[title],22,"Text",true)));
            string description = success ? (remove ? text["RemoveNote"] : String.Format(text["Installed"], Version))
                : stopped ? "" : text[error];
            var note = Label(description,15,"Muted");
            note.Margin = new Thickness(0,14,0,14);
            body.Children.Add(note);
            if (success && !remove)
            {
                if (images || audio || video)
                {
                    body.Children.Add(Label(text["DefaultNote"],14,"Muted"));
                }
                var choose = ActionButton("Defaults","Secondary", OpenDefaults);
                choose.HorizontalAlignment = HorizontalAlignment.Left;
                choose.Margin = new Thickness(0,12,0,6);
                body.Children.Add(choose);
                Footer("Finish", "Quiet", Close);
                Footer("Open", "Primary", () => {
                    try { if (!sandbox) Launch(openSettings); Close(); }
                    catch (Exception) { notice = "LaunchFailed"; Draw(); }
                });
            }
            else if (!silent && !success && !stopped && error != "RecoveryFailed" && error != "Downgrade" && error != "MissingInstall")
            {
                Footer("Close","Quiet", Close);
                Footer("Retry", error == "MissingVC" ? "Secondary" : "Primary", Inspect);
                if (error == "MissingVC")
                    Footer("Microsoft","Primary", () => {
                        try { if (!sandbox) Process.Start(new ProcessStartInfo(Redistributable) { UseShellExecute = true }); }
                        catch (Exception) { notice = "MissingVC"; Draw(); }
                    });
            }
            else Footer(success ? "Finish" : "Close", "Primary", Close);
            if (notice != null) body.Children.Add(Label(notice == "MissingVC" ? Redistributable : text[notice],14,"DangerBrush"));
        }

        void OpenDefaults()
        {
            try { if (!sandbox) Shell.OpenDefaults(images || audio || video); }
            catch (Exception) { notice = "DefaultsFailed"; Draw(); }
        }

        void Draw()
        {
            var focused = Keyboard.FocusedElement as FrameworkElement;
            string keep = focused == null ? "" : AutomationProperties.GetAutomationId(focused);
            body.Children.Clear();
            actions.Children.Clear();
            Header();
            if (stage == "Options") Options();
            else if (stage == "Progress") Progress();
            else Result();
            scroll.ScrollToTop();
            if (advanced && stage == "Options") scroll.ScrollToBottom();
            if (keep != "") RestoreFocus(body,keep);
            if (stage == "Options" && !advanced && keep == "")
                Dispatcher.BeginInvoke(new Action(() => {
                    if (stage == "Options" && IsVisible)
                    {
                        var area = SystemParameters.WorkArea;
                        Top = Math.Max(area.Top, area.Top + (area.Height - ActualHeight) / 2);
                    }
                }), System.Windows.Threading.DispatcherPriority.Loaded);
        }

        static bool RestoreFocus(DependencyObject root, string id)
        {
            if (AutomationProperties.GetAutomationId(root) == id && root is Control)
                return ((Control)root).Focus();
            foreach (var child in LogicalTreeHelper.GetChildren(root))
                if (child is DependencyObject && RestoreFocus((DependencyObject)child,id)) return true;
            return false;
        }

        void CancelWork()
        {
            if (running && work.Cancel()) UpdateProgress("Cancelling",-1);
        }

        // All file I/O and COM shell work stays on this dedicated STA. Worker
        // notifications are phase changes or integer byte percentages only.
        void StartWorker(Action job, Action done)
        {
            running = true;
            stage = "Progress";
            phase = "Checking";
            progress = -1;
            work = new Operation();
            work.Progress = (key,n) => Dispatcher.BeginInvoke(new Action(() => {
                if (phase != "Cancelling") UpdateProgress(key,n);
            }));
            Draw();
            var worker = new Thread(() => {
                Exception failure = null;
                try { job(); work.Check(); }
                catch (Exception e) { failure = e; }
                Dispatcher.BeginInvoke(new Action(() => {
                    running = false;
                    if (failure == null) done();
                    else
                    {
                        bool stopped = failure is OperationCanceledException;
                        result = stopped ? 2 : 1;
                        error = Describe(failure);
                        stage = stopped ? "Cancelled" : "Failed";
                        Draw();
                    }
                }));
            });
            worker.SetApartmentState(ApartmentState.STA);
            worker.Start();
        }

        void Inspect()
        {
            notice = null;
            StartWorker(() => {
                if (!remove) CheckPrerequisites(missingRuntime);
                work.Phase("Verifying");
                CheckParent();
                prior = Directory.Exists(target) ? Verify(target) : Directory.Exists(previous) ? Verify(previous) : null;
                if (prior == null && remove) throw new SetupFailure("MissingInstall");
                if (!remove && prior != null && SemVer.Compare(Version,prior.version) < 0)
                    throw new SetupFailure("Downgrade");
            }, () => {
                bool fresh = prior == null;
                mode = remove ? "Uninstall" : fresh ? "Install" : prior.version == Version ? "Reinstall" : "Upgrade";
                if (!initialized)
                {
                    configure = fresh;
                    desktop = !fresh && prior.desktop;
                    images = fresh || prior.images;
                    audio = fresh || prior.audio;
                    video = fresh || prior.video;
                    initialized = true;
                }
                stage = "Options";
                result = 2;
                Draw();
            });
        }

        void Start()
        {
            if (running) return;
            StartWorker(() => { work.Expected = prior; Execute(updating); }, () => {
                result = 0;
                stage = "Complete";
                Draw();
                if (configure && !remove) OpenDefaults();
            });
        }

        static string Describe(Exception e)
        {
            var expected = e as SetupFailure;
            if (expected != null) return expected.Key;
            if (e is InvalidDataException || e is FileNotFoundException || e is FormatException)
                return "Modified";
            return "Repair";
        }

        // The helper has already authenticated this installer. Do not offer
        // options, retry through a wizard, or launch again from a Finish page.
        public int RunRestart()
        {
            updating = true;
            Loaded += delegate {
                StartWorker(() => Execute(true), () => { result = 0; Close(); });
            };
            ShowDialog();
            return result;
        }

        public int Run(bool missing, bool update)
        {
            missingRuntime = missing;
            updating = update;
            Loaded += delegate { Inspect(); };
            ShowDialog();
            return result;
        }

        public static void Report(Exception e)
        {
            var text = new SetupText();
            MessageBox.Show(text[Describe(e)], text["Setup"], MessageBoxButton.OK, MessageBoxImage.Error);
        }
    }
}

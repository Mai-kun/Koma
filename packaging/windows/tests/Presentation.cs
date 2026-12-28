// Load the exact compiled setup and run its entry point on an STA dispatcher.
// Only --test-root is used. No production automation switches or injected pages.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Reflection;
using System.Windows;
using System.Windows.Automation;
using System.Windows.Automation.Peers;
using System.Windows.Automation.Provider;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using System.Windows.Threading;

static class Presentation
{
    static string folder, scenario;
    static readonly Stopwatch Watch = Stopwatch.StartNew();
    static readonly Dictionary<string,Control> Controls = new Dictionary<string,Control>();
    static int step;
    static Window window;
    static bool finished, captured;
    static Exception failure;

    static void Check(bool ok, string error)
    {
        if (!ok) throw new Exception(error);
    }

    static void Inspect(DependencyObject item)
    {
        var control = item as Control;
        if (control is Button || control is CheckBox)
        {
            string key = AutomationProperties.GetAutomationId(control);
            var peer = UIElementAutomationPeer.CreatePeerForElement(control);
            Check(key.Length > 0 && peer != null && peer.GetName().Length > 0, "Inaccessible control " + key);
            Check(!control.IsEnabled || (control.Focusable && control.IsTabStop), "Keyboard " + key);
            Controls.Add(key,control);
        }
        var label = item as TextBlock;
        if (label != null && label.IsVisible)
            Check(label.ActualHeight + 1 >= label.DesiredSize.Height - label.Margin.Top - label.Margin.Bottom,
                  "Clipped label " + label.Text);
        for (int i=0; i<VisualTreeHelper.GetChildrenCount(item); i++) Inspect(VisualTreeHelper.GetChild(item,i));
    }

    static bool Has(string key) { return Controls.ContainsKey(key); }

    static void Click(string key)
    {
        Check(Has(key) && Controls[key].IsEnabled, "Unavailable action " + key);
        ((IInvokeProvider)UIElementAutomationPeer.CreatePeerForElement(Controls[key])
            .GetPattern(PatternInterface.Invoke)).Invoke();
    }

    static void Capture(string name, int dpi = 96)
    {
        var root = (FrameworkElement)window.Content;
        double scale = dpi / 96.0;
        var image = new RenderTargetBitmap((int)Math.Ceiling(root.ActualWidth * scale),
            (int)Math.Ceiling(root.ActualHeight * scale), dpi, dpi, PixelFormats.Pbgra32);
        image.Render(root);
        var encoder = new PngBitmapEncoder();
        encoder.Frames.Add(BitmapFrame.Create(image));
        using (var file = new FileStream(Path.Combine(folder,name+".png"), FileMode.CreateNew))
            encoder.Save(file);
        Console.WriteLine("{0} {1}x{2} at {3} DPI",name,image.PixelWidth,image.PixelHeight,dpi);
    }

    static void Advance()
    {
        if (finished || Application.Current.Windows.Count == 0) return;
        window = Application.Current.Windows[0];
        if (!window.IsVisible) return;
        Check(Watch.Elapsed.TotalSeconds < 90, "Timed out " + scenario + " " + step);
        window.UpdateLayout();
        Controls.Clear();
        Inspect(window);
        var type = window.GetType();
        var flags = BindingFlags.Instance | BindingFlags.NonPublic;
        var stage = (string)type.GetField("stage",flags).GetValue(window);
        if (stage == "Progress")
        {
            int value = (int)type.GetField("progress",flags).GetValue(window);
            if (!captured && value >= 1 && value < 100)
            {
                if (scenario == "cancel") Click("Cancel");
                else if (scenario == "install") Capture("progress");
                captured = true;
            }
            return;
        }
        if (stage == "Failed")
        {
            string key = (string)type.GetField("error",flags).GetValue(window);
            Check(scenario == "missing" && key == "MissingVC" && Has("Microsoft") ||
                  scenario == "busy" && key == "Running" || scenario == "rollback" && key == "Repair",
                  "Unexpected error " + key);
            Capture(scenario);
            finished = true;
            Click("Close");
            return;
        }
        if (stage == "Complete" || stage == "Cancelled")
        {
            Check((scenario == "cancel") == (stage == "Cancelled"), "Wrong completion");
            if (scenario == "install" || scenario == "cancel") Check(captured, "Missed extraction");
            if (scenario == "install") Check(Has("Open") && Has("Defaults"), "Missing completion controls");
            Capture(scenario+"-result");
            finished = true;
            Click(Has("Finish") ? "Finish" : "Close");
            return;
        }
        if (stage != "Options") return;
        if (scenario == "main")
        {
            bool dark = (bool)type.GetField("dark",flags).GetValue(window);
            switch (step++)
            {
                case 0:
                    foreach (var key in new[]{"Images","Audio","Video","Configure"})
                        Check(((CheckBox)Controls[key]).IsChecked == true, "Missing default " + key);
                    if (!dark) Click("Theme");
                    return;
                case 1:
                    Capture("dark-en");
                    foreach (int d in new[]{120,144,192}) Capture("dark-en-"+d,d);
                    Controls["Images"].Focus();
                    Check(Controls["Images"].MoveFocus(new TraversalRequest(FocusNavigationDirection.Next))
                          && Controls["Audio"].IsKeyboardFocused, "Tab order");
                    return;
                case 2:
                    Capture("keyboard");
                    Controls["Theme"].Focus();
                    Keyboard.ClearFocus();
                    Click("Theme");
                    return;
                case 3: Capture("light-en"); Click("Language"); return;
                case 4: Capture("light-ru"); Click("Theme"); return;
                case 5: Capture("dark-ru"); Click("Advanced"); return;
                case 6:
                    Check(Has("Settings"), "Advanced missing");
                    Capture("advanced-ru");
                    Capture("advanced-ru-192",192);
                    finished = true;
                    Click("Cancel");
                    return;
            }
        }
        if (step++ > 0) return;
        string action = Has("Uninstall") ? "Uninstall" : Has("Upgrade") ? "Upgrade" :
                        Has("Reinstall") ? "Reinstall" : "Install";
        if (scenario == "upgrade" || scenario == "reinstall" || scenario == "uninstall")
        {
            Check(action.ToLowerInvariant() == scenario, "Operation " + action);
            Capture(scenario);
        }
        if (scenario == "install")
        {
            var peer = UIElementAutomationPeer.CreatePeerForElement(Controls["Audio"]);
            ((IToggleProvider)peer.GetPattern(PatternInterface.Toggle)).Toggle();
            Check(((CheckBox)Controls["Audio"]).IsChecked == false, "Toggle");
        }
        Click(action);
    }

    [STAThread]
    static int Main(string[] args)
    {
        folder = Path.GetFullPath(args[1]);
        scenario = args[2];
        var root = Path.Combine(folder,"Programs");
        Directory.CreateDirectory(root);
        Environment.SetEnvironmentVariable("KOMA_HOME",Path.Combine(folder,"home"));
        System.Threading.Thread.CurrentThread.CurrentUICulture = new CultureInfo(
            scenario == "missing" || scenario == "uninstall" ? "ru-RU" : "en-US");
        var app = new Application { ShutdownMode = ShutdownMode.OnExplicitShutdown };
        var options = new List<string> { "--test-root", root };
        if (scenario == "missing") options.Add("--simulate-missing-runtime");
        if (scenario == "uninstall") options.Add("--uninstall");
        if (scenario == "rollback") options.Add("--simulate-failure");
        var timer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(35) };
        timer.Tick += delegate {
            try { Advance(); }
            catch (Exception e) { failure = e; timer.Stop(); if (window != null) window.Close(); }
        };
        timer.Start();
        var assembly = Assembly.LoadFile(Path.GetFullPath(args[0]));
        int result = (int)assembly.EntryPoint.Invoke(null, new object[]{options.ToArray()});
        timer.Stop();
        app.Shutdown();
        if (failure != null) throw failure;
        Check(finished && result == (scenario=="main" || scenario=="cancel" ? 2 :
              scenario=="missing" || scenario=="busy" || scenario=="rollback" ? 1 : 0), "Exit " + result);
        Console.WriteLine("PASS " + scenario + " " + result);
        return 0;
    }
}

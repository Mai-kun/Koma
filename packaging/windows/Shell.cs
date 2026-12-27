// Per-user registration. Windows owns the user's choice of default application.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text.RegularExpressions;
using Microsoft.Win32;

internal static class Shell
{
    const string Id = "org.koma.Koma";
    const string Uninstall = @"Software\Microsoft\Windows\CurrentVersion\Uninstall\" + Id;
    const string Capabilities = @"Software\" + Id + @"\Capabilities";
    const string Apps = @"Software\RegisteredApplications";
    const string Classes = @"Software\Classes\";

    [DllImport("shell32.dll")]
    static extern void SHChangeNotify(int change, uint flags, IntPtr first, IntPtr second);

    static string[] Selected(string dir, bool images, bool audio, bool video)
    {
        var result = new List<string>();
        foreach (var line in File.ReadAllLines(Path.Combine(dir, "extensions.txt")))
        {
            if (!Regex.IsMatch(line, @"^(image|audio|video):[a-z0-9]+$"))
                throw new InvalidDataException("Invalid media extension list.");
            var pair = line.Split(':');
            if (pair[0] == "image" ? images : pair[0] == "audio" ? audio : video)
                result.Add(pair[1]);
        }
        return result.ToArray();
    }

    // Keep an explicit list of values, including those in shared shell keys.
    // Uninstall never deletes entire registry trees or touches UserChoice.
    static IEnumerable<Tuple<string, string, string>> Values(
        string dir, string version, bool desktop, string[] extensions)
    {
        var exe = Path.Combine(dir, "Koma.exe");
        var icon = "\"" + exe + "\",0";
        yield return Tuple.Create(Uninstall, "KomaOwner", exe);
        yield return Tuple.Create(Uninstall, "KomaExtensions", string.Join(",", extensions));
        yield return Tuple.Create(Uninstall, "KomaDesktop", desktop.ToString());
        yield return Tuple.Create(Uninstall, "DisplayName", "Koma");
        yield return Tuple.Create(Uninstall, "DisplayVersion", version);
        yield return Tuple.Create(Uninstall, "DisplayIcon", icon);
        yield return Tuple.Create(Uninstall, "InstallLocation", dir);
        yield return Tuple.Create(Uninstall, "UninstallString",
            "\"" + Path.Combine(dir, "Uninstall.exe") + "\" --uninstall");
        if (extensions.Length == 0) yield break;
        yield return Tuple.Create(Capabilities, "ApplicationName", "Koma");
        yield return Tuple.Create(Capabilities, "ApplicationDescription", "Image viewer and media player");
        yield return Tuple.Create(Capabilities, "ApplicationIcon", icon);
        foreach (var ext in extensions)
        {
            if (!Regex.IsMatch(ext, @"^[a-z0-9]+$")) throw new InvalidDataException("Unexpected extension.");
            var progId = Id + "." + ext;
            yield return Tuple.Create(Classes + progId, "", "Koma " + ext.ToUpperInvariant());
            yield return Tuple.Create(Classes + progId + @"\DefaultIcon", "", icon);
            yield return Tuple.Create(Classes + progId + @"\shell\open\command", "",
                "\"" + exe + "\" \"%1\"");
            yield return Tuple.Create(Classes + "." + ext + @"\OpenWithProgids", progId, "");
            yield return Tuple.Create(Capabilities + @"\FileAssociations", "." + ext, progId);
        }
        yield return Tuple.Create(Apps, Id, Capabilities);
    }

    static object Read(RegistryKey root, string path, string name)
    {
        using (var key = root.OpenSubKey(path))
            return key == null ? null : key.GetValue(name, null, RegistryValueOptions.DoNotExpandEnvironmentNames);
    }

    static void Prune(RegistryKey root, string path)
    {
        if (path == Apps || path.StartsWith(Classes + ".")) return;
        while (path != "Software" && path != Classes.TrimEnd('\\') && path.StartsWith("Software\\"))
        {
            using (var key = root.OpenSubKey(path))
                if (key == null || key.SubKeyCount != 0 || key.ValueCount != 0) return;
            root.DeleteSubKey(path, false);
            if (path == Uninstall) return;
            path = Path.GetDirectoryName(path);
        }
    }

    // A caller can exercise the exact registry operations under a disposable
    // private test key without invoking shortcuts or shell notifications.
    internal static void Register(RegistryKey root, string dir, string version,
        bool desktop, bool images, bool audio, bool video, bool upgrade, bool remove,
        Stack<Action> undo = null)
    {
        string exe = Path.Combine(dir, "Koma.exe");
        bool owned = exe.Equals(Read(root, Uninstall, "KomaOwner"));
        if (remove && !owned) return;
        if (!remove)
        {
            using (var key = root.OpenSubKey(Uninstall))
                if (key != null && (!owned || !upgrade))
                    throw new IOException("An unrelated Koma registration exists.");
        }
        string old = Read(root, Uninstall, "DisplayVersion") as string ?? "";
        var previous = (Read(root, Uninstall, "KomaExtensions") as string ?? "")
            .Split(new[]{','}, StringSplitOptions.RemoveEmptyEntries);
        bool wasDesktop = "True".Equals(Read(root, Uninstall, "KomaDesktop"));
        var before = new List<Tuple<string, string, string>>();
        if (owned) before.AddRange(Values(dir, old, wasDesktop, previous));
        if (remove)
        {
            before.Reverse();
            foreach (var entry in before)
            {
                if (!entry.Item3.Equals(Read(root, entry.Item1, entry.Item2))) continue;
                using (var key = root.OpenSubKey(entry.Item1, true))
                    key.DeleteValue(entry.Item2, false);
                Prune(root, entry.Item1);
            }
            return;
        }

        var selected = new List<string>(Selected(dir, images, audio, video));
        foreach (var ext in previous)
            if (!selected.Contains(ext)) selected.Add(ext);
        if (previous.Length == 0 && selected.Count > 0)
            using (var key = root.OpenSubKey(Capabilities))
                if (key != null) throw new IOException("Application capabilities already registered.");
        foreach (var ext in selected)
            if (Array.IndexOf(previous, ext) < 0)
                using (var key = root.OpenSubKey(Classes + Id + "." + ext))
                    if (key != null) throw new IOException("Program identifier already registered.");
        var entries = new List<Tuple<string, string, string>>(Values(dir, version, desktop || wasDesktop, selected.ToArray()));
        foreach (var entry in entries)
        {
            object value = Read(root, entry.Item1, entry.Item2);
            if (value != null && !before.Contains(Tuple.Create(entry.Item1, entry.Item2, value as string)))
                throw new IOException("A shell registration is already in use: " + entry.Item1);
        }
        foreach (var entry in entries)
        {
            object original = Read(root, entry.Item1, entry.Item2);
            if (entry.Item3.Equals(original)) continue;
            if (original != null && !before.Contains(Tuple.Create(entry.Item1, entry.Item2, original as string)))
                throw new IOException("Registration changed during installation.");
            using (var key = root.CreateSubKey(entry.Item1))
                key.SetValue(entry.Item2, entry.Item3, RegistryValueKind.String);
            if (undo != null) undo.Push(() => {
                if (!entry.Item3.Equals(Read(root, entry.Item1, entry.Item2))) return;
                using (var key = root.OpenSubKey(entry.Item1, true))
                {
                    if (original == null) key.DeleteValue(entry.Item2, false);
                    else key.SetValue(entry.Item2, original, RegistryValueKind.String);
                }
                if (original == null) Prune(root, entry.Item1);
            });
        }
    }

    static void Shortcut(Environment.SpecialFolder folder, string dir, bool remove, bool upgrade,
                         Stack<Action> undo = null)
    {
        var parent = Environment.GetFolderPath(folder);
        if (string.IsNullOrEmpty(parent)) throw new IOException("Shortcut directory unavailable.");
        string path = Path.Combine(parent, "Koma.lnk");
        string exe = Path.Combine(dir, "Koma.exe");
        dynamic shell = Activator.CreateInstance(Type.GetTypeFromProgID("WScript.Shell", true));
        if (File.Exists(path))
        {
            if ((File.GetAttributes(path) & FileAttributes.ReparsePoint) != 0)
                throw new IOException("Refusing to follow a shortcut symlink.");
            dynamic old = shell.CreateShortcut(path);
            bool ours = string.Equals((string)old.TargetPath, exe, StringComparison.OrdinalIgnoreCase)
                        && old.Arguments == "" && old.Description == Id;
            if (remove) { if (ours) File.Delete(path); return; }
            if (!upgrade || !ours) throw new IOException("Shortcut already exists: " + path);
        }
        else if (!remove && undo != null)
        {
            string tmp = Path.Combine(parent, "Koma-" + Guid.NewGuid().ToString("N") + ".lnk");
            try
            {
                dynamic link = shell.CreateShortcut(tmp);
                link.TargetPath = exe;
                link.Description = Id;
                link.WorkingDirectory = dir;
                link.Save();
                File.Move(tmp, path);
                undo.Push(() => Shortcut(folder, dir, true, true));
            }
            finally { if (File.Exists(tmp)) File.Delete(tmp); }
        }
    }

    internal static void Rollback(Stack<Action> undo)
    {
        var failures = new List<Exception>();
        while (undo.Count > 0)
            try { undo.Pop()(); }
            catch (Exception e) { failures.Add(e); }
        if (failures.Count > 0) throw new AggregateException("Incomplete shell rollback.", failures);
    }

    internal static void Install(string dir, string version, bool desktop, bool images,
        bool audio, bool video, bool defaults, bool upgrade, Stack<Action> undo)
    {
        // Check for conflicting shortcuts before making any shell changes.
        Shortcut(Environment.SpecialFolder.Programs, dir, false, upgrade);
        if (desktop) Shortcut(Environment.SpecialFolder.DesktopDirectory, dir, false, upgrade);
        Register(Registry.CurrentUser, dir, version, desktop, images, audio, video, upgrade, false, undo);
        Shortcut(Environment.SpecialFolder.Programs, dir, false, upgrade, undo);
        if (desktop) Shortcut(Environment.SpecialFolder.DesktopDirectory, dir, false, upgrade, undo);
        SHChangeNotify(0x08000000, 0, IntPtr.Zero, IntPtr.Zero);
        if (defaults)
        {
            try { Process.Start(images || audio || video ? "ms-settings:defaultapps?registeredAppUser=" + Id : "ms-settings:defaultapps"); }
            catch (System.ComponentModel.Win32Exception)
            {
                try { Process.Start("ms-settings:defaultapps"); }
                catch (System.ComponentModel.Win32Exception)
                {
                    System.Windows.Forms.MessageBox.Show("Choose Koma in Windows Settings under Apps, Default apps.");
                }
            }
        }
    }

    internal static void Remove(string dir)
    {
        if (!Path.Combine(dir, "Koma.exe").Equals(Read(Registry.CurrentUser, Uninstall, "KomaOwner"))) return;
        Shortcut(Environment.SpecialFolder.Programs, dir, true, true);
        if ("True".Equals(Read(Registry.CurrentUser, Uninstall, "KomaDesktop")))
            Shortcut(Environment.SpecialFolder.DesktopDirectory, dir, true, true);
        Register(Registry.CurrentUser, dir, "", false, false, false, false, true, true);
        SHChangeNotify(0x08000000, 0, IntPtr.Zero, IntPtr.Zero);
    }

#if SHELL_TEST
    // Test the package's complete router inventory independently of Selected().
    // Each category must stand alone, and upgrading must keep prior choices.
    static void CheckCategory(RegistryKey root, string dir, string category)
    {
        string[] lines = File.ReadAllLines(Path.Combine(dir, "extensions.txt"));
        string associations = Capabilities + @"\FileAssociations";
        string expected = "\"" + Path.Combine(dir, "Koma.exe") + "\" \"%1\"";
        var all = new HashSet<string>();
        int count = 0;
        foreach (string line in lines)
        {
            string[] pair = line.Split(':');
            if (pair.Length != 2 || !all.Add(pair[1]))
                throw new IOException("Malformed or overlapping categories.");
            if (pair[0] == category) count++;
        }
        if (count == 0) throw new IOException("Empty category " + category);
        Register(root, dir, "0.1.1-rc.1", false, category == "image", category == "audio",
                 category == "video", false, false);
        Register(root, dir, "0.1.1-rc.2", false, false, false, false, true, false);
        using (var key = root.OpenSubKey(associations))
            if (key == null || key.ValueCount != count ||
                !"0.1.1-rc.2".Equals(Read(root, Uninstall, "DisplayVersion")))
                throw new IOException("Unexpected upgrade inventory.");
        foreach (string line in lines)
        {
            string[] pair = line.Split(':');
            string ext = "." + pair[1], progId = Id + ext;
            bool selected = pair[0] == category;
            if (!object.Equals(Read(root, associations, ext), selected ? progId : null) ||
                !object.Equals(Read(root, Classes + ext + @"\OpenWithProgids", progId), selected ? "" : null) ||
                !object.Equals(Read(root, Classes + progId + @"\shell\open\command", ""), selected ? expected : null))
                throw new IOException("Incorrect registration for " + ext);
        }
        Register(root, dir, "", false, false, false, false, true, true);
        foreach (string item in all)
        {
            string ext = "." + item;
            if (Read(root, associations, ext) != null ||
                Read(root, Classes + ext + @"\OpenWithProgids", Id + ext) != null ||
                Read(root, Classes + Id + ext + @"\shell\open\command", "") != null)
                throw new IOException("Residual registration for " + ext);
        }
        Console.WriteLine("{0}: {1} types, quoted commands, RC upgrade and removal PASS", category, count);
    }

    // Compile this file alone. The real shell, per-extension user choices and
    // global registration keys stay untouched throughout this protocol test.
    static void Main(string[] args)
    {
        string dir = Path.GetFullPath(args[0]);
        string test = @"Software\Koma-test-" + Guid.NewGuid().ToString("N");
        using (var root = Registry.CurrentUser.CreateSubKey(test))
        try
        {
            using (var key = root.CreateSubKey(Classes + ".mp4")) key.SetValue("", "Other.Player");
            using (var key = root.CreateSubKey(Apps)) key.SetValue("Other.Player", "untouched");
            foreach (string category in new[] {"image", "audio", "video"})
                CheckCategory(root, dir, category);
            Register(root, dir, "0.0.1", true, true, false, false, false, false);
            string png = Classes + @".png\OpenWithProgids";
            string mp3 = Classes + @".mp3\OpenWithProgids";
            if (!Capabilities.Equals(Read(root, Apps, Id)) ||
                !"".Equals(Read(root, png, Id + ".png")) || Read(root, mp3, Id + ".mp3") != null)
                throw new IOException("Wrong application registration or category isolation.");
            Console.WriteLine("Image Open With, capabilities, category isolation PASS");
            var undo = new Stack<Action>();
            Register(root, dir, "0.0.2", false, false, true, true, true, false, undo);
            Rollback(undo);
            if (!"0.0.1".Equals(Read(root, Uninstall, "DisplayVersion")) ||
                !"".Equals(Read(root, png, Id + ".png")) || Read(root, mp3, Id + ".mp3") != null)
                throw new IOException("Registration rollback failed.");
            Console.WriteLine("Restore prior version and categories after failed upgrade PASS");
            Register(root, dir, "0.0.2", false, false, true, true, true, false);
            string command = Classes + Id + @".mp4\shell\open\command";
            string expected = "\"" + Path.Combine(dir, "Koma.exe") + "\" \"%1\"";
            if (!"".Equals(Read(root, png, Id + ".png")) || !"".Equals(Read(root, mp3, Id + ".mp3"))
                || !expected.Equals(Read(root, command, "")) || !"True".Equals(Read(root, Uninstall, "KomaDesktop")))
                throw new IOException("Registration upgrade failed.");
            Console.WriteLine("Upgrade, category addition, quoted media command PASS");
            using (var key = root.OpenSubKey(png, true)) key.SetValue("Another.App", "kept");
            using (var key = root.OpenSubKey(command, true)) key.SetValue("", "changed");
            try
            {
                Register(root, dir, "0.0.3", false, false, false, false, true, false);
                throw new InvalidOperationException("Accepted conflicting shell command.");
            }
            catch (IOException) { }
            Register(root, dir, "", false, false, false, false, true, true);
            if (Read(root, Apps, Id) != null || Read(root, Uninstall, "KomaOwner") != null ||
                !"Other.Player".Equals(Read(root, Classes + ".mp4", "")) ||
                !"untouched".Equals(Read(root, Apps, "Other.Player")) ||
                Read(root, png, Id + ".png") != null || !"kept".Equals(Read(root, png, "Another.App")) ||
                !"changed".Equals(Read(root, command, "")))
                throw new IOException("Unsafe unregistration.");
            Console.WriteLine("Refuse takeover, preserve modified and unrelated values, uninstall PASS");
        }
        finally { Registry.CurrentUser.DeleteSubKeyTree(test); }
    }
#endif
}

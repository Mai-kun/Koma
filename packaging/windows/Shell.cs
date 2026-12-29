// Per-user registration. Windows owns the user's choice of default application.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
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

    [DllImport("shlwapi.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    static extern int AssocQueryStringW(uint flags, uint kind, string extension, string extra,
        StringBuilder value, ref uint length);

    static string Query(string ext, uint kind)
    {
        // ASSOCF_INIT_IGNOREUNKNOWN | ASSOCF_NOFIXUPS | ASSOCF_NOTRUNCATE.
        // Query the current user's default verb, without the Unknown fallback.
        uint length = 512;
        var buffer = new StringBuilder((int)length);
        int hr = AssocQueryStringW(0x520, kind, "." + ext, null, buffer, ref length);
        if (hr != 0 && length > 512 && length <= 32768)
        {
            buffer = new StringBuilder((int)length);
            hr = AssocQueryStringW(0x520, kind, "." + ext, null, buffer, ref length);
        }
        // Distinguish ERROR_NO_ASSOCIATION from a failed lookup. An unexpected
        // failure must not make it safe to remove a potential active handler.
        if (hr == unchecked((int)0x80070483)) return "";
        return hr == 0 ? buffer.ToString() : null;
    }

    static string Identity(string exe, string progId, string executable, string appId)
    {
        // A packaged app may have only an AppUserModelID, or a broker as
        // its executable. A ProgID without a usable command can be stale.
        if (progId.Length == 0 || progId.Equals("Unknown", StringComparison.OrdinalIgnoreCase))
            return "unknown";
        if (progId.StartsWith("AppX", StringComparison.OrdinalIgnoreCase))
            return appId.Contains("!") ? "other" : "unknown";
        if (exe.Equals(executable, StringComparison.OrdinalIgnoreCase)) return "koma";
        if (progId.StartsWith(Id + ".", StringComparison.OrdinalIgnoreCase) ||
            !Regex.IsMatch(executable, @"^[A-Za-z]:[\\/]")) return "unknown";
        return "other";
    }

    static string Effective(string dir, string ext)
    {
        // ASSOCSTR_PROGID, ASSOCSTR_EXECUTABLE and ASSOCSTR_APPID (shlwapi.h).
        string progId = Query(ext, 20) ?? "";
        return Identity(Path.Combine(dir, "Koma.exe"), progId, Query(ext, 2) ?? "",
            progId.StartsWith("AppX", StringComparison.OrdinalIgnoreCase) ? Query(ext, 21) ?? "" : "");
    }

    static bool Protect(string ext)
    {
        string progId = Query(ext, 20);
        return progId == null || progId.Equals(Id + "." + ext, StringComparison.OrdinalIgnoreCase);
    }

    static string[] Selected(string dir, bool images, bool audio, bool video)
    {
        var result = new List<string>();
        foreach (var line in File.ReadAllLines(Path.Combine(dir, "extensions.txt")))
        {
            if (!Regex.IsMatch(line, @"\A(image|audio|video):[a-z0-9]+\z"))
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
        string dir, string version, bool desktop, string[] extensions, string selection = null)
    {
        var exe = Path.Combine(dir, "Koma.exe");
        var icon = "\"" + exe + "\",0";
        yield return Tuple.Create(Uninstall, "KomaOwner", exe);
        yield return Tuple.Create(Uninstall, "KomaExtensions", string.Join(",", extensions));
        if (selection != null) yield return Tuple.Create(Uninstall, "KomaSelection", selection);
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
            if (!Regex.IsMatch(ext, @"\A[a-z0-9]+\z")) throw new InvalidDataException("Unexpected extension.");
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

    static string[] Split(string csv)
    {
        return csv.Length == 0 ? new string[0] : csv.Split(',');
    }

    static void Delete(RegistryKey root, Tuple<string,string,string> entry, Stack<Action> undo)
    {
        using (var key = root.OpenSubKey(entry.Item1, true))
        {
            if (key == null || !entry.Item3.Equals(key.GetValue(entry.Item2, null,
                    RegistryValueOptions.DoNotExpandEnvironmentNames))) return;
            key.DeleteValue(entry.Item2, false);
        }
        if (undo != null) undo.Push(() => {
            if (Read(root, entry.Item1, entry.Item2) != null) return;
            using (var key = root.CreateSubKey(entry.Item1))
                key.SetValue(entry.Item2, entry.Item3, RegistryValueKind.String);
        });
        Prune(root, entry.Item1);
    }

    // A caller can exercise the exact registry operations under a disposable
    // private test key without invoking shortcuts or shell notifications.
    internal static void Register(RegistryKey root, string dir, string version,
        bool desktop, bool images, bool audio, bool video, bool upgrade, bool remove,
        Stack<Action> undo = null, string[] replacement = null, Func<string,bool> protect = null)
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
        var previous = Split(Read(root, Uninstall, "KomaExtensions") as string ?? "");
        var priorSelection = Read(root, Uninstall, "KomaSelection") as string;
        bool wasDesktop = "True".Equals(Read(root, Uninstall, "KomaDesktop"));
        var before = new List<Tuple<string, string, string>>();
        if (owned) before.AddRange(Values(dir, old, wasDesktop, previous, priorSelection));
        if (remove)
        {
            before.Reverse();
            foreach (var entry in before) Delete(root, entry, null);
            return;
        }

        var supported = new HashSet<string>(Selected(dir, true, true, true));
        var recorded = new HashSet<string>(previous);
        if (recorded.Count != previous.Length || !recorded.IsSubsetOf(supported))
            throw new InvalidDataException("Invalid registration record.");
        var choices = new List<string>(replacement ?? Selected(dir, images, audio, video));
        // Legacy installations recorded the registered set only. Once a user
        // deselects a current default, preserve its working handler separately
        // until Windows has a different default and the user applies again.
        if (replacement == null)
            foreach (var ext in priorSelection == null ? previous : Split(priorSelection))
            {
                if (!recorded.Contains(ext)) throw new InvalidDataException("Invalid saved selection.");
                if (!choices.Contains(ext)) choices.Add(ext);
            }
        var selected = new List<string>(choices);
        foreach (var ext in previous)
            if (!selected.Contains(ext) && (replacement == null || protect(ext))) selected.Add(ext);
        if (previous.Length == 0 && selected.Count > 0)
            using (var key = root.OpenSubKey(Capabilities))
                if (key != null) throw new IOException("Application capabilities already registered.");
        foreach (var ext in selected)
            if (Array.IndexOf(previous, ext) < 0)
                using (var key = root.OpenSubKey(Classes + Id + "." + ext))
                    if (key != null) throw new IOException("Program identifier already registered.");
        var entries = new List<Tuple<string, string, string>>(Values(dir, version,
            desktop || wasDesktop, selected.ToArray(), string.Join(",", choices)));
        foreach (var entry in entries)
        {
            object value = Read(root, entry.Item1, entry.Item2);
            var actual = Tuple.Create(entry.Item1, entry.Item2, value as string);
            if (value == null || before.Contains(actual)) continue;
            // An explicit repair may restore missing quotes around our own
            // command. Never adopt a redirected command or someone else's key.
            if (replacement != null && before.Contains(entry) &&
                entry.Item3 == "\"" + exe + "\" \"%1\"" &&
                (actual.Item3 == exe + " \"%1\"" || actual.Item3 == "\"" + exe + "\" %1" ||
                 actual.Item3 == exe + " %1"))
                before.Add(actual);
            else throw new IOException("A shell registration is already in use: " + entry.Item1);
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
        if (replacement != null)
        {
            before.Reverse();
            foreach (var entry in before)
                if (!entries.Exists(e => e.Item1 == entry.Item1 && e.Item2 == entry.Item2))
                    Delete(root, entry, undo);
        }
    }

    static bool Registered(RegistryKey root, string dir, string ext)
    {
        foreach (var entry in Values(dir, "", false, new[]{ext}))
            if (entry.Item1 != Uninstall && !entry.Item3.Equals(Read(root, entry.Item1, entry.Item2)))
                return false;
        return true;
    }

    static void Manage(RegistryKey root, string dir, string version, string apply, bool sandbox)
    {
        string[] inventory = Selected(dir, true, true, true);
        if (apply != null)
        {
            string[] requested = Split(apply);
            var seen = new HashSet<string>();
            foreach (string ext in requested)
                if (!seen.Add(ext) || Array.IndexOf(inventory, ext) < 0)
                    throw new InvalidDataException("Invalid extension selection.");

            var undo = new Stack<Action>();
            try
            {
                Register(root, dir, version, false, false, false, false, true, false, undo, requested,
                    ext => !sandbox && Protect(ext));
            }
            catch { Rollback(undo); throw; }
            if (!sandbox) SHChangeNotify(0x08000000, 0, IntPtr.Zero, IntPtr.Zero);
        }

        var choices = new HashSet<string>(Split(Read(root, Uninstall, "KomaSelection") as string ??
            Read(root, Uninstall, "KomaExtensions") as string ?? ""));
        // The helper emits only a bounded ASCII protocol over the parent's
        // redirected stdout. No paths or other applications' names cross it.
        foreach (string ext in inventory)
            Console.WriteLine("{0}\t{1}\t{2}\t{3}", ext, choices.Contains(ext) ? 1 : 0,
                Registered(root, dir, ext) ? 1 : 0, sandbox ? "unknown" : Effective(dir, ext));
    }

    static string TestKey(string dir)
    {
        using (var hash = SHA256.Create())
            return @"Software\Koma-test-" + BitConverter.ToString(
                hash.ComputeHash(Encoding.Unicode.GetBytes(dir.ToUpperInvariant()))).Replace("-", "");
    }

    // Setup verifies both the installation and its sandbox flag before
    // dispatch. Test roots cannot touch live registrations or notify Explorer.
    internal static void Associations(string dir, string version, string apply, bool sandbox)
    {
        if (sandbox)
        {
            using (var root = Registry.CurrentUser.CreateSubKey(TestKey(dir)))
            {
                if (root.ValueCount == 0 && root.SubKeyCount == 0)
                    Register(root, dir, version, false, false, false, false, false, false);
                Manage(root, dir, version, apply, true);
            }
            return;
        }
        Manage(Registry.CurrentUser, dir, version, apply, false);
    }

    internal static void RemoveTest(string dir)
    {
        string test = TestKey(dir);
        using (var root = Registry.CurrentUser.OpenSubKey(test))
            if (root == null || !Path.Combine(dir, "Koma.exe").Equals(Read(root, Uninstall, "KomaOwner"))) return;
        Registry.CurrentUser.DeleteSubKeyTree(test);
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
        bool audio, bool video, bool upgrade, Stack<Action> undo)
    {
        // Check for conflicting shortcuts before making any shell changes.
        Shortcut(Environment.SpecialFolder.Programs, dir, false, upgrade);
        if (desktop) Shortcut(Environment.SpecialFolder.DesktopDirectory, dir, false, upgrade);
        Register(Registry.CurrentUser, dir, version, desktop, images, audio, video, upgrade, false, undo);
        Shortcut(Environment.SpecialFolder.Programs, dir, false, upgrade, undo);
        if (desktop) Shortcut(Environment.SpecialFolder.DesktopDirectory, dir, false, upgrade, undo);
        SHChangeNotify(0x08000000, 0, IntPtr.Zero, IntPtr.Zero);
    }

    static bool SupportsAppPage(int build, int revision)
    {
        // Same April 2023 cumulative update boundary as src/paths/defaults.rs.
        return build >= 22631 || (build == 22621 && revision >= 1555) ||
               (build == 22000 && revision >= 1817);
    }

    internal static void OpenDefaults(bool registered)
    {
        const string page = "ms-settings:defaultapps";
        if (registered)
        {
            try
            {
                const string key = @"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
                int build;
                var revision = Read(Registry.LocalMachine, key, "UBR");
                if (Int32.TryParse(Read(Registry.LocalMachine, key, "CurrentBuildNumber") as string, out build)
                    && SupportsAppPage(build, revision is int ? (int)revision : 0)
                    && Capabilities.Equals(Read(Registry.CurrentUser, Apps, Id))
                    && "Koma".Equals(Read(Registry.CurrentUser, Capabilities, "ApplicationName")))
                {
                    var target = page + "?registeredAppUser=" + Uri.EscapeDataString(Id);
                    Process.Start(new ProcessStartInfo(target) { UseShellExecute = true });
                    return;
                }
            }
            catch (System.ComponentModel.Win32Exception) {}
            catch (UnauthorizedAccessException) {}
            catch (System.Security.SecurityException) {}
            catch (IOException) {}
        }
        Process.Start(new ProcessStartInfo(page) { UseShellExecute = true });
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
    static void CheckSelection(RegistryKey root, string dir)
    {
        if (SupportsAppPage(19045, 6000) || SupportsAppPage(22000, 1816) || SupportsAppPage(22621, 1554)
            || !SupportsAppPage(22000, 1817) || !SupportsAppPage(22621, 1555) || !SupportsAppPage(26100, 0))
            throw new IOException("Unexpected Default Apps support threshold.");
        string exe = Path.Combine(dir, "Koma.exe");
        if (Identity(exe, Id + ".mp4", exe, "") != "koma" ||
            Identity(exe, Id + ".mp4", "", "") != "unknown" ||
            Identity(exe, Id + ".mp4", @"C:\Other\Koma.exe", "") != "unknown" ||
            Identity(exe, "Other.Player", @"C:\Other\Koma.exe", "") != "other" ||
            Identity(exe, "AppX123", "", "Example_abc!App") != "other" ||
            Identity(exe, "AppX123", "", "") != "unknown" ||
            Identity(exe, "", exe, "") != "unknown")
            throw new IOException("Ambiguous default handler.");

        Register(root, dir, "0.1.3", false, true, true, true, false, false);
        using (var key = root.OpenSubKey(Uninstall, true)) key.SetValue("KomaSelection", "mp4,exe");
        try
        {
            Register(root, dir, "0.1.4", false, false, false, false, true, false);
            throw new InvalidOperationException("Accepted unknown saved extension.");
        }
        catch (InvalidDataException) {}
        using (var key = root.OpenSubKey(Uninstall, true)) key.DeleteValue("KomaSelection");
        var all = Selected(dir, true, true, true);
        string command = Classes + Id + @".mp4\shell\open\command";
        using (var key = root.OpenSubKey(command, true)) key.SetValue("", exe + " %1");
        using (var key = root.OpenSubKey(Capabilities + @"\FileAssociations", true))
            key.DeleteValue(".png");
        if (Registered(root, dir, "mp4") || Registered(root, dir, "png"))
            throw new IOException("Did not detect damaged handlers.");
        var undo = new Stack<Action>();
        Register(root, dir, "0.1.4", false, false, false, false, true, false, undo,
                 new[]{"mp4", "png"}, ext => false);
        if (!Registered(root, dir, "png") || !Registered(root, dir, "mp4") ||
            Registered(root, dir, "mp3")) throw new IOException("Failed individual selection.");
        Rollback(undo);
        if (Read(root, Uninstall, "KomaSelection") != null || !Registered(root, dir, "mp3") ||
            !(exe + " %1").Equals(Read(root, command, "")) || Registered(root, dir, "png"))
            throw new IOException("Failed to undo individual selection.");
        Register(root, dir, "0.1.4", false, false, false, false, true, false, undo,
                 new[]{"png"}, ext => ext == "mp4");
        Register(root, dir, "0.1.5", false, false, false, false, true, false);
        if (!"png".Equals(Read(root, Uninstall, "KomaSelection")) ||
            !Registered(root, dir, "mp4") || !Registered(root, dir, "png") || Registered(root, dir, "mp3"))
            throw new IOException("Lost individual choices or broke a default during upgrade.");
        Register(root, dir, "0.1.5", false, false, false, false, true, false, undo,
                 new string[0], ext => false);
        if (Read(root, Apps, Id) != null || Read(root, command, "") != null)
            throw new IOException("Deselect All left a stale registration.");
        Register(root, dir, "0.1.5", false, false, false, false, true, false, undo, all, ext => false);
        foreach (var ext in all)
            if (!Registered(root, dir, ext)) throw new IOException("Missing " + ext);
        Register(root, dir, "", false, false, false, false, true, true);
        Console.WriteLine("Handler identity, MP4 repair, selection, rollback, defaults and upgrade PASS");
    }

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
            CheckSelection(root, dir);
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

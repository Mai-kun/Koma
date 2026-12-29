// Build twice with the .NET Framework compiler. The small uninstaller has
// no payload. Setup embeds it and the exact portable archive as resources.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.IO.Compression;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text.RegularExpressions;
using System.Threading;
using System.Web.Script.Serialization;
using Microsoft.Win32;

[assembly: AssemblyTitle("Koma Setup")]
[assembly: AssemblyProduct("Koma")]
static partial class Setup
{
    const string Manifest = "MANIFEST.sha256", Marker = ".koma-install.json", Uninstaller = "Uninstall.exe";
    static readonly Assembly Self = Assembly.GetExecutingAssembly();
    static readonly JavaScriptSerializer Json = new JavaScriptSerializer();
    static string parent, target, previous;
    static bool silent, sandbox, remove, restart, fail, failExtraction, failLaunch, desktop, images, audio, video;

    // A single worker owns an operation. The UI can request cancellation until
    // the first irreversible change. Cleanup and rollback are never cancellable.
    sealed class Operation
    {
        int state; // 0 preparing, 1 cancelled, 2 committing
        public Receipt Expected;
        public Action<string, int> Progress = delegate {};
        public bool Cancel() { return Interlocked.CompareExchange(ref state, 1, 0) == 0; }
        public bool Cancellable { get { return Volatile.Read(ref state) == 0; } }
        public void Check()
        {
            if (Volatile.Read(ref state) == 1) throw new OperationCanceledException();
        }
        public void Commit()
        {
            Interlocked.CompareExchange(ref state, 2, 0);
            Check();
        }
        public void Phase(string key) { Progress(key, -1); }
        long bytes, total;
        int last = -1;
        public void Measure(ZipArchive zip)
        {
            foreach (var e in zip.Entries)
            {
                Require(e.Length >= 0 && e.Length <= 1024L * 1024 * 1024 - total, "Invalid installer entry.");
                total += e.Length;
            }
            Require(total > 0, "Empty package.");
        }
        public void Added(int count)
        {
            bytes += count;
            int value = (int)(100 * bytes / total);
            if (value != last) Progress("Extracting", last = value);
        }
    }

    sealed class SetupFailure : Exception
    {
        public readonly string Key;
        public SetupFailure(string key, Exception cause = null) : base(key, cause) { Key = key; }
    }

    static Operation work = new Operation();
    static string Version { get { return Self.GetCustomAttribute<AssemblyInformationalVersionAttribute>().InformationalVersion; } }

    public sealed class Receipt
    {
        public string owner, manifest, uninstaller, version;
        public bool sandbox, desktop, images, audio, video;
    }

    static void Require(bool ok, string detail)
    {
        if (!ok) throw new InvalidDataException(detail);
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    static extern IntPtr LoadLibraryExW(string path, IntPtr file, uint flags);
    [DllImport("kernel32.dll", ExactSpelling = true)]
    static extern bool FreeLibrary(IntPtr module);

    // Test the system dependencies from runtime_pe.py without searching the
    // installer folder, working directory or PATH. This cannot test a GL context.
    static bool SystemLibrary(string name)
    {
        const uint LoadLibrarySearchSystem32 = 0x800;
        var module = LoadLibraryExW(Path.Combine(Environment.SystemDirectory, name),
                                    IntPtr.Zero, LoadLibrarySearchSystem32);
        if (module == IntPtr.Zero) return false;
        FreeLibrary(module);
        return true;
    }

    const string Redistributable = "https://aka.ms/vc14/vc_redist.x64.exe";

    static void CheckPrerequisites(bool simulateMissingRuntime)
    {
        work.Phase("Checking");
        int build;
        var installed = Registry.GetValue(@"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
                                          "CurrentBuildNumber", null) as string;
        if (!Environment.Is64BitOperatingSystem || !Int32.TryParse(installed, out build) || build < 19041)
            throw new SetupFailure("MissingWindows");
        object release = Registry.GetValue(@"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\NET Framework Setup\NDP\v4\Full",
                                           "Release", null);
        if (!(release is int) || (int)release < 528040) throw new SetupFailure("MissingNet");
        if (simulateMissingRuntime || !SystemLibrary("vcruntime140.dll")) throw new SetupFailure("MissingVC");
        if (!SystemLibrary("opengl32.dll") || (NeedsVulkan() && !SystemLibrary("vulkan-1.dll")))
            throw new SetupFailure("MissingGraphics");
    }

    // Read the embedded audit before touching a previous installation. Legacy
    // packages may import Vulkan, even when playback uses only OpenGL.
    static bool UsesVulkan(Dictionary<string, object> group)
    {
        return ((Dictionary<string, object>)group["prerequisites"]).ContainsKey("vulkan-1.dll");
    }

    static bool NeedsVulkan()
    {
        using (var data = Self.GetManifestResourceStream("payload"))
        using (var zip = new ZipArchive(data, ZipArchiveMode.Read))
        {
            var entry = zip.GetEntry("Koma/BUILD-INFO.json");
            Require(entry != null && entry.Length <= Json.MaxJsonLength, "Invalid build record.");
            using (var reader = new StreamReader(entry.Open()))
            {
                var info = Json.Deserialize<Dictionary<string, object>>(reader.ReadToEnd());
                var runtime = (Dictionary<string, object>)info["runtime"];
                return UsesVulkan(runtime) || (runtime.ContainsKey("tools") &&
                    UsesVulkan((Dictionary<string, object>)runtime["tools"]));
            }
        }
    }

    static void Plain(string path)
    {
        Require((File.GetAttributes(path) & FileAttributes.ReparsePoint) == 0,
            "Koma Setup cannot use links or junctions. " + path);
    }

    static void CheckParent()
    {
        for (var dir = new DirectoryInfo(parent); dir != null; dir = dir.Parent)
            if (dir.Exists) Plain(dir.FullName);
    }

    static string Hash(string path)
    {
        Plain(path);
        using (var stream = File.OpenRead(path))
        using (var sha = SHA256.Create())
            return BitConverter.ToString(sha.ComputeHash(stream)).Replace("-", "").ToLowerInvariant();
    }

    // The only subdirectories are flat license and private CLI directories.
    // No directory entries, alternate streams, relative segments or devices.
    static void Allow(string name)
    {
        const string stem = @"[a-zA-Z0-9_-][a-zA-Z0-9_+.-]{0,100}";
        Require(Regex.IsMatch(name, @"\A(?:licenses/[a-f0-9]{64}\.txt|" + stem + @"[a-zA-Z0-9]|"
                + @"tools/(?:ffmpeg\.exe|ffprobe\.exe|" + stem + @"\.[dD][lL][lL]))\z")
             && !Regex.IsMatch(Path.GetFileName(name), @"\A(con|prn|aux|nul|com[0-9]|lpt[0-9])(\.|$)",
                               RegexOptions.IgnoreCase | RegexOptions.CultureInvariant)
             && !name.Equals("licenses", StringComparison.OrdinalIgnoreCase)
             && !name.Equals("tools", StringComparison.OrdinalIgnoreCase)
             && !name.Equals(Uninstaller, StringComparison.OrdinalIgnoreCase), "Invalid package path.");
    }

    static string VersionOf(string root)
    {
        var path = Path.Combine(root, "BUILD-INFO.json");
        Plain(path);
        var info = Json.Deserialize<Dictionary<string, object>>(File.ReadAllText(path));
        Require((string)info["id"] == "org.koma.Koma" && (string)info["target"] == "x86_64-pc-windows-msvc",
            "Expected Koma for Windows x64.");
        Require((info.ContainsKey("bundled_cli") && (bool)info["bundled_cli"]) ==
                Directory.Exists(Path.Combine(root, "tools")), "Incorrect export tools directory.");
        string version = (string)info["version"];
        SemVer.Compare(version, version);
        return version;
    }

    // Verify exact membership, including unexpected empty directories. Never
    // let the manifest direct recursive deletion or grant ownership of a link.
    static Receipt Verify(string root, Dictionary<string,string> files = null)
    {
        Plain(root);
        string marker = Path.Combine(root, Marker), manifest = Path.Combine(root, Manifest);
        Plain(marker);
        var receipt = Json.Deserialize<Receipt>(File.ReadAllText(marker));
        Require(receipt.owner == "org.koma.Koma" && receipt.sandbox == sandbox
                && receipt.manifest == Hash(manifest) && receipt.version == VersionOf(root),
                "The folder is not an intact Koma installation.");
        var expected = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        expected.Add(Marker, Hash(marker));
        expected.Add(Manifest, receipt.manifest);
        expected.Add(Uninstaller, receipt.uninstaller);
        foreach (var line in File.ReadLines(manifest))
        {
            Require(Regex.IsMatch(line, @"\A[a-f0-9]{64}  "), "Invalid file manifest.");
            var name = line.Substring(66);
            Allow(name);
            expected.Add(name, line.Substring(0, 64));
        }
        foreach (string name in new[] {"BUILD-INFO.json", "extensions.txt", "Koma.exe"})
            Require(expected.ContainsKey(name), "Missing " + name);
        if (Directory.Exists(Path.Combine(root, "tools")))
            Require(expected.ContainsKey("tools/ffmpeg.exe") && expected.ContainsKey("tools/ffprobe.exe"),
                    "Incomplete bundled export tools.");
        foreach (string path in Paths(root))
        {
            string key = path.Substring(root.Length + 1).Replace('\\', '/');
            Require(expected.ContainsKey(key) && expected[key] == Hash(path),
                "Unexpected or modified file. Move personal files outside the installation. " + key);
            if (files != null) files.Add(path, expected[key]);
            expected.Remove(key);
        }
        Require(expected.Count == 0, "The installation is incomplete.");
        return receipt;
    }

    static IEnumerable<string> Paths(string root)
    {
        foreach (var path in Directory.GetFiles(root)) yield return path;
        foreach (string dir in Directory.GetDirectories(root))
        {
            Plain(dir);
            string name = Path.GetFileName(dir);
            Require((name == "licenses" || name == "tools") && Directory.GetDirectories(dir).Length == 0,
                    "Unexpected folder. " + dir);
            var paths = Directory.GetFiles(dir);
            Require(paths.Length > 0, "Unexpected empty folder. " + dir);
            foreach (var path in paths) yield return path;
        }
    }

    static void RemoveEmptyDirectories(string root)
    {
        Plain(root);
        foreach (var name in new[] {"licenses", "tools"})
        {
            string dir = Path.Combine(root, name);
            if (Directory.Exists(dir)) { Plain(dir); Directory.Delete(dir); }
        }
        Directory.Delete(root);
    }

    static void Retire(string root)
    {
        var files = new Dictionary<string, string>();
        Verify(root, files);
        foreach (var file in files)
        {
            Plain(root);
            Plain(Path.GetDirectoryName(file.Key));
            Require(Hash(file.Key) == file.Value, "A file changed during removal.");
            File.Delete(file.Key);
        }
        RemoveEmptyDirectories(root);
    }

    static void WriteNew(Stream input, string path, long length, Dictionary<string,string> created, bool measure = false)
    {
        var output = new FileStream(path, FileMode.CreateNew, FileAccess.Write, FileShare.None);
        try
        {
            using (output)
            {
                var buffer = new byte[65536];
                int n;
                while ((n = input.Read(buffer, 0, buffer.Length)) != 0)
                {
                    work.Check();
                    length -= n;
                    Require(length >= 0, "Oversized installer entry.");
                    output.Write(buffer, 0, n);
                    if (measure) work.Added(n);
                }
                Require(length == 0, "Truncated installer entry.");
            }
        }
        finally { created.Add(path, Hash(path)); }
    }

    static Receipt Extract(string stage)
    {
        var created = new Dictionary<string,string>();
        try { return Extract(stage, created); }
        catch
        {
            // Partial extractions do not yet have a valid receipt. Never use
            // recursive removal or delete an unknown/replaced stage entry.
            if (Directory.Exists(stage))
            {
                CheckParent();
                Plain(stage);
                foreach (var file in created)
                {
                    Plain(stage);
                    Plain(Path.GetDirectoryName(file.Key));
                    if (File.Exists(file.Key) && Hash(file.Key) == file.Value) File.Delete(file.Key);
                }
                RemoveEmptyDirectories(stage);
            }
            throw;
        }
    }

    static Receipt Extract(string stage, Dictionary<string,string> created)
    {
        Directory.CreateDirectory(stage);
        Plain(stage);
        long remaining = 1024L * 1024 * 1024;
        using (var data = Self.GetManifestResourceStream("payload"))
        using (var zip = new ZipArchive(data, ZipArchiveMode.Read))
        {
            Require(zip.Entries.Count <= 4096, "Invalid installer entry count.");
            work.Measure(zip);
            bool hasTools = zip.GetEntry("Koma/tools/ffmpeg.exe") != null;
            foreach (var entry in zip.Entries)
            {
                Require(entry.FullName.StartsWith("Koma/", StringComparison.Ordinal) &&
                        entry.Length >= 0 && entry.Length <= remaining, "Invalid installer entry.");
                remaining -= entry.Length;
                string name = entry.FullName.Substring(5);
                Allow(name);
                Plain(stage);
                string path = Path.Combine(stage, name);
                if (name.Contains("/")) Plain(Directory.CreateDirectory(Path.GetDirectoryName(path)).FullName);
                using (var input = entry.Open()) WriteNew(input, path, entry.Length, created, true);
                if (failExtraction && (!hasTools || name.StartsWith("tools/", StringComparison.Ordinal)))
                    throw new IOException("Simulated extraction failure.");
            }
        }
        work.Phase("Verifying");
        string helper = Path.Combine(stage, Uninstaller);
        using (var data = Self.GetManifestResourceStream("uninstaller")) WriteNew(data, helper, data.Length, created);
        var receipt = new Receipt {
            owner = "org.koma.Koma", sandbox = sandbox, version = VersionOf(stage),
            manifest = Hash(Path.Combine(stage, Manifest)), uninstaller = Hash(helper),
            desktop = desktop, images = images, audio = audio, video = video
        };
        using (var data = new MemoryStream(System.Text.Encoding.UTF8.GetBytes(Json.Serialize(receipt))))
            WriteNew(data, Path.Combine(stage, Marker), data.Length, created);
        Require(receipt.version == Version, "Incorrect payload version.");
        return Verify(stage);
    }

    static void Closed(string dir)
    {
        try { CheckClosed(dir); }
        catch (IOException e) { throw new SetupFailure("Running", e); }
        catch (UnauthorizedAccessException e) { throw new SetupFailure("Running", e); }
    }

    static void CheckClosed(string dir)
    {
        // A mapped executable cannot be opened for writing. Do not stop other processes.
        using (File.Open(Path.Combine(dir, "Koma.exe"), FileMode.Open, FileAccess.ReadWrite, FileShare.None)) {}
        string tools = Path.Combine(dir, "tools");
        if (!Directory.Exists(tools)) return;
        Plain(tools);
        foreach (string name in new[] {"ffmpeg.exe", "ffprobe.exe"})
            using (File.Open(Path.Combine(tools, name), FileMode.Open, FileAccess.ReadWrite, FileShare.None)) {}
    }

    // A transient sharing violation can leave the validated predecessor stranded
    // between directory moves. Recheck ownership before one bounded recovery.
    static void RestorePredecessor(bool simulateBusy)
    {
        try
        {
            if (simulateBusy) throw new IOException("Simulated sharing violation.", unchecked((int)0x80070020));
            Directory.Move(previous, target);
            return;
        }
        catch (Exception e)
        {
            int code = e.HResult & 0xffff;
            if (!(e is IOException || e is UnauthorizedAccessException) ||
                (code != 5 && code != 32 && code != 33)) throw;
        }
        Verify(previous);
        Closed(previous);
        Directory.Move(previous, target); // Never replace a racing destination.
    }

    static void Apply(bool updating)
    {
        work.Check();
        work.Phase("Verifying");
        CheckParent();
        Directory.CreateDirectory(parent);
        Receipt old = Directory.Exists(target) ? Verify(target) : null;
        Receipt backup = Directory.Exists(previous) ? Verify(previous) : null;
        if (!silent)
        {
            var actual = old ?? backup;
            var expected = work.Expected;
            if (actual == null ? expected != null : expected == null || actual.version != expected.version ||
                actual.manifest != expected.manifest || actual.uninstaller != expected.uninstaller)
                throw new SetupFailure("Changed");
        }
        // An interrupted swap may have moved the previous install out of the way.
        if (backup != null)
        {
            Closed(previous);
            if (old == null)
            {
                work.Commit();
                work.Phase("Recovering");
                try { RestorePredecessor(false); old = Verify(target); }
                catch (Exception e) { throw new SetupFailure("RecoveryFailed", e); }
            }
        }
        Require(!updating || old != null, "Installation was removed. Run setup manually.");
        if (old != null) Closed(target);
        if (remove)
        {
            Require(old != null, "Koma is not installed.");
            work.Commit();
            work.Phase("Removing");
            if (!sandbox) Shell.Remove(target);
            else Shell.RemoveTest(target);
            if (Directory.Exists(previous)) Retire(previous);
            Retire(target);
            return;
        }
        if (old != null)
        {
            desktop |= old.desktop;
            images |= old.images;
            audio |= old.audio;
            video |= old.video;
        }
        string stage = Path.Combine(parent, "Koma-stage-" + Guid.NewGuid().ToString("N"));
        work.Check();
        var next = Extract(stage);
        try
        {
            work.Commit();
            work.Phase("Installing");
            if (old != null)
            {
                int order = SemVer.Compare(next.version, old.version);
                if (order < 0) throw new SetupFailure("Downgrade");
                Require(!updating || order > 0, "This version is already installed.");
                if (Directory.Exists(previous)) Retire(previous);
                Closed(target);
                Directory.Move(target, previous);
            }
            bool published = false;
            var undo = new Stack<Action>();
            try
            {
                Directory.Move(stage, target);
                published = true;
                if (fail) throw new IOException("Simulated interrupted installation.");
                if (!sandbox)
                {
                    work.Phase("Registering");
                    // A previously enabled group can now contain individual opt-outs.
                    // Only expand a category newly requested in this installation.
                    try { Shell.Install(target, next.version, desktop, images && (old == null || !old.images),
                            audio && (old == null || !old.audio), video && (old == null || !old.video),
                            old != null, undo); }
                    catch (IOException e) { throw new SetupFailure("Conflict", e); }
                }
                work.Phase("Finalizing");
                if (restart)
                {
                    var installed = Verify(target);
                    Require(installed.manifest == next.manifest && installed.version == next.version
                            && installed.uninstaller == next.uninstaller, "Installed identity changed.");
                    Launch(false);
                }
            }
            catch
            {
                work.Phase("Recovering");
                try
                {
                    try { Shell.Rollback(undo); }
                    finally
                    {
                        if (published) Directory.Move(target, stage);
                        if (old != null) RestorePredecessor(fail);
                    }
                }
                catch (Exception e) { throw new SetupFailure("RecoveryFailed", e); }
                throw;
            }
        }
        finally { if (Directory.Exists(stage)) Retire(stage); }
        // Keep one verified predecessor through restart, until the next upgrade or removal.
    }

    static void Launch(bool openSettings)
    {
        var launch = new ProcessStartInfo(Path.Combine(target, "Koma.exe")) {
            UseShellExecute = false, WorkingDirectory = target
        };
        if (openSettings)
        {
            launch.EnvironmentVariables["KOMA_PANEL"] = "settings";
            launch.EnvironmentVariables["KOMA_SETTINGS_PAGE"] = "0";
        }
        // Exercise the real CreateProcess failure path in a disposable install.
        // A regular executable cannot also be a working directory.
        if (failLaunch) launch.WorkingDirectory = launch.FileName;
        using (var started = Process.Start(launch))
            Require(started != null, "Windows could not start Koma.");
    }

    // One STA owns the shell COM objects, mutex and rollback stack throughout.
    static void Execute(bool updating)
    {
        bool acquired;
        using (var gate = new Mutex(true, @"Local\org.koma.Koma.Setup", out acquired))
        {
            if (!acquired) throw new SetupFailure("Busy");
            try { Apply(updating); }
            finally { gate.ReleaseMutex(); }
        }
    }

    [STAThread]
    static int Main(string[] args)
    {
        int pid = 0, helperPid = 0;
        try
        {
            bool testPrerequisites = false, missingRuntime = false;
            silent = Array.IndexOf(args, "--silent") >= 0;
            parent = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Programs");
#if UNINSTALLER
            // Handle this before remove is set. Malformed management commands
            // must never fall through to uninstall or accept an arbitrary target.
            if (Array.IndexOf(args, "--associations") >= 0)
            {
                int count = args.Length;
                if (count >= 4 && args[count - 2] == "--test-root")
                {
                    sandbox = true;
                    parent = args[count - 1];
                    Require(Regex.IsMatch(parent, @"^[A-Za-z]:[\\/]") && Directory.Exists(parent), "Invalid test directory.");
                    parent = Path.GetFullPath(parent);
                    count -= 2;
                }
                Require((count == 2 || (count == 3 && args[2].StartsWith("--apply=", StringComparison.Ordinal)))
                        && args[0] == "--silent" && args[1] == "--associations", "Invalid association request.");
                target = Path.Combine(parent, "Koma");
                Require(String.Equals(Self.Location, Path.Combine(target, Uninstaller), StringComparison.OrdinalIgnoreCase),
                        "Only the installed copy can manage file types.");
                bool acquired;
                using (var gate = new Mutex(true, @"Local\org.koma.Koma.Setup", out acquired))
                {
                    if (!acquired) throw new SetupFailure("Busy");
                    try
                    {
                        CheckParent();
                        Shell.Associations(target, Verify(target).version, count == 3 ? args[2].Substring(8) : null, sandbox);
                    }
                    finally { gate.ReleaseMutex(); }
                }
                return 0;
            }
#endif
            for (int i = 0; i < args.Length; ++i)
                switch (args[i])
                {
                    case "--silent": break;
                    case "--test-root":
                        sandbox = true;
                        parent = args[++i];
                        Require(Regex.IsMatch(parent, @"^[A-Za-z]:[\\/]") && Directory.Exists(parent), "Invalid test directory.");
                        parent = Path.GetFullPath(parent);
                        break;
                    case "--simulate-failure": fail = true; break;
                    case "--simulate-extract-failure": failExtraction = true; break;
                    case "--simulate-launch-failure": failLaunch = restart = true; break;
                    case "--test-prerequisites": testPrerequisites = true; break;
                    case "--simulate-missing-runtime": missingRuntime = true; break;
                    case "--wait-pid": pid = int.Parse(args[++i]); Require(pid > 0, "Invalid PID."); break;
                    case "--wait-helper": helperPid = int.Parse(args[++i]); Require(helperPid > 0, "Invalid helper PID."); break;
                    case "--restart": restart = true; break;
                    case "--uninstall": remove = true; break;
                    default: throw new ArgumentException("Unknown setup option.");
                }
            Require(!(fail || failExtraction || failLaunch || testPrerequisites || missingRuntime) || sandbox,
                    "Diagnostics require a test directory.");
#if UNINSTALLER
            remove = true;
#else
            Require(Self.GetManifestResourceInfo("payload") != null && Self.GetManifestResourceInfo("uninstaller") != null,
                    "Missing installer resources.");
#endif
            Require(!remove || !(testPrerequisites || missingRuntime), "Use setup to test prerequisites.");
            if (!remove && (silent || testPrerequisites)) CheckPrerequisites(missingRuntime);
            if (testPrerequisites) return 0;
            target = Path.Combine(parent, "Koma");
            previous = Path.Combine(parent, "Koma.previous");
            foreach (int wait in new[]{pid,helperPid}) if (wait != 0)
            {
                try
                {
                    using (var p = Process.GetProcessById(wait))
                        Require(p.WaitForExit(120000), "Please close Koma before updating.");
                }
                catch (ArgumentException) {} // Already exited.
            }
            // A running image cannot delete itself. Relaunch the small helper from a
            // unique temporary file, outside the installation, before touching it.
            if (remove && String.Equals(Self.Location, Path.Combine(target, Uninstaller), StringComparison.OrdinalIgnoreCase))
            {
                string helper = Path.Combine(Path.GetTempPath(), "Koma-remove-" + Guid.NewGuid().ToString("N") + ".exe");
                File.Copy(Self.Location, helper, false);
                string options = "--uninstall --wait-pid " + Process.GetCurrentProcess().Id
                    + (sandbox ? " --test-root \"" + parent.TrimEnd('\\') + "\"" : "") + (silent ? " --silent" : "");
                Process.Start(new ProcessStartInfo(helper, options) { WorkingDirectory = Path.GetTempPath(), UseShellExecute = false });
                return 0;
            }
            if (!silent) return new SetupWindow().Run(missingRuntime, helperPid != 0);
            if (restart && helperPid != 0 && !remove) return new SetupWindow().RunRestart();
            Execute(helperPid != 0);
            return 0;
        }
        catch (Exception e)
        {
            if (!silent || (restart && helperPid != 0 && !sandbox)) SetupWindow.Report(e);
            return 1;
        }
    }
}

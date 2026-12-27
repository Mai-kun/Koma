#if UPDATE_TEST
// Test transport only. Compile instead of GitHub.cs for the disposable signed upgrade test.
using System;
using System.IO;
using System.Collections.Generic;
using System.Web.Script.Serialization;

internal static class GitHub
{
    static Stream Open(string name)
    {
        string root = Environment.GetEnvironmentVariable("KOMA_TEST_FEED");
        if (String.IsNullOrEmpty(root) || Path.GetFullPath(root) != root ||
            name != Path.GetFileName(name) || name.Contains(":"))
            throw new InvalidDataException("Expected absolute synthetic feed directory and plain filename.");
        return File.OpenRead(Path.Combine(root, name));
    }

    public static string Latest(string channel, string current)
    {
        if (channel != "stable" && channel != "preview") throw new InvalidDataException();
        using (var stream = Open("update-manifest.json"))
        using (var reader = new StreamReader(stream))
        {
            if (stream.Length > 16384) throw new InvalidDataException("Manifest too large.");
            var manifest = new JavaScriptSerializer().Deserialize<Dictionary<string, object>>(reader.ReadToEnd());
            string version = (string)manifest["version"];
            if (SemVer.Compare(version, current) <= 0 ||
                (channel == "stable" && version.Split('+')[0].Contains("-"))) return null;
            return version;
        }
    }

    public static void Fetch(string version, string name, Stream output, long limit, Action<long> progress)
    {
        if (name != "update-manifest.json" && name != "update-manifest.sig" &&
            name != "Koma-" + version + "-windows-x64-setup.exe") throw new InvalidDataException();
        using (var stream = Open(name))
        {
            int count;
            long total = 0;
            byte[] buf = new byte[65536];
            while ((count = stream.Read(buf, 0, buf.Length)) > 0)
            {
                total += count;
                if (total > limit) throw new InvalidDataException("Asset too large.");
                output.Write(buf, 0, count);
                if (progress == null) continue;
                progress(total);
                string mode = Environment.GetEnvironmentVariable("KOMA_TEST_CANCEL");
                if (mode == "1") throw new OperationCanceledException("Synthetic interrupted download.");
                if (mode == "wait") System.Threading.Thread.Sleep(30000);
            }
        }
    }
}
#endif

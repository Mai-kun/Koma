using System;
using System.IO;
using System.Security.Cryptography;
using System.Web.Script.Serialization;

// Offline tests compiled with the production selector and verifier.
internal static class UpdateTests
{
    static int checks;

    static void Check(bool ok, string name)
    {
        if (!ok) throw new Exception("Failed: " + name);
        checks++;
    }

    static void Reject(Action action, string name)
    {
        try { action(); }
        catch (InvalidDataException) { checks++; return; }
        catch (FormatException) { checks++; return; }
        throw new Exception("Unexpected acceptance: " + name);
    }

    static string Release(string version, bool preview = false, int setup = 512,
                          int manifest = 512, int signature = 384)
    {
        var assets = Array.ConvertAll(new[] {
            "Koma-" + version + "-windows-x64-setup.exe",
            "update-manifest.json", "update-manifest.sig"
        }, name => new { name, state = "uploaded",
            size = name == "update-manifest.sig" ? signature :
                   name == "update-manifest.json" ? manifest : setup });
        return new JavaScriptSerializer().Serialize(new {
            draft = false, tag_name = "v" + version, prerelease = preview, assets
        });
    }

    static void Versions()
    {
        var ordered = new[] {
            "1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-alpha.beta", "1.0.0-beta",
            "1.0.0-beta.2", "1.0.0-beta.11", "1.0.0-beta.999999999999999999999",
            "1.0.0-rc.1", "1.0.0", "1.0.1", "1.2.0", "1.10.0", "2.0.0"
        };
        for (int i = 1; i < ordered.Length; i++)
        {
            string a = ordered[i - 1], b = ordered[i];
            Check(SemVer.Compare(a, b) < 0 && SemVer.Compare(b, a) > 0, a + " < " + b);
        }
        Check(SemVer.Compare("1.0.0+build-1", "1.0.0+build-2") == 0, "metadata");
        foreach (var bad in new[] { null, "", "1.0", "01.0.0", "0.1.0-01", "0.1.0-", "0.1.0+",
                                    "0.1.0-a..b", "0.1.0\n", "v1.0.0", "1.0.0/../" })
            Reject(() => SemVer.Compare(bad, "1.0.0"), "invalid version " + bad);
    }

    static void Discovery()
    {
        const string first = "0.1.1-rc.1", second = "0.1.1-rc.2";
        const string installer = "Koma-0.1.1-rc.2-windows-x64-setup.exe";
        string pair = "[" + Release(second, true, 105731072) + "," + Release(first, true) + "]";
        Check(GitHub.Select(pair, "preview", first) == second, "upgrade from RC1 to RC2");
        Check(GitHub.Select(pair, "stable", first) == null, "stable ignores RC2");
        Check(GitHub.Select(pair, "preview", second) == null, "RC2 is current");
        string numeric = "[" + Release("0.1.1") + "," + Release(second, true) + "]";
        foreach (var installed in new[] { first, second })
            foreach (var channel in new[] { "stable", "preview" })
                Check(GitHub.Select(numeric, channel, installed) == "0.1.1", "numeric upgrade from " + installed);
        Check(GitHub.Select(numeric, "stable", "0.1.1") == null, "never reinstall or downgrade");
        Check(GitHub.Select("[" + Release("0.1.2") + "]", "stable", "0.1.1") == "0.1.2", "next patch");
        Check(GitHub.ReleasePage(1).AbsoluteUri ==
              "https://api.github.com/repos/Mai-kun/Koma/releases?per_page=100&page=1",
              "public anonymous release endpoint");
        Reject(() => GitHub.ReleasePage(5), "pagination cap");
        Check(GitHub.AssetUri(second, installer).AbsoluteUri ==
              "https://github.com/Mai-kun/Koma/releases/download/v0.1.1-rc.2/" + installer,
              "installer bound to approved release");
        Reject(() => GitHub.AssetUri(first, installer), "different release installer");
        Reject(() => GitHub.AssetUri(second, "../" + installer), "relative path");
        foreach (var bad in new[] {
            Release(second, true, setup: 255), Release(second, true, setup: 536870913),
            Release(second, true, signature: 383), Release(second, true, signature: 1025),
            Release(second, true, manifest: 16385)
        })
            Reject(() => GitHub.Select("[" + bad + "]", "preview", first), "asset size");

        string stable = Release("1.10.0"), list = "[" + stable + "]";
        string mixed = "[" + Release("2.0.0-rc.1", true) + "," + stable + "," +
                       Release("1.2.0") + ",{\"draft\":true,\"tag_name\":\"v3.0.0\"}]";
        Check(GitHub.Select(mixed, "stable", "1.0.0") == "1.10.0", "stable ordering");
        Check(GitHub.Select(mixed, "preview", "1.0.0") == "2.0.0-rc.1", "preview opt in");
        Check(GitHub.Select(list, "preview", "1.10.0-rc.1") == "1.10.0", "preview graduation");
        Check(GitHub.Select(mixed, "stable", "2.0.0") == null, "downgrade");
        Check(GitHub.Select(list, "stable", "1.10.0+local") == null, "same version");
        Check(GitHub.Select("[]", "stable", "1.0.0") == null, "empty list");
        Check(GitHub.Select("[" + Release("2.0.0-beta") + "]", "stable", "1.0.0") == null,
              "mislabeled preview");
        Reject(() => GitHub.Select(list, "nightly", "1.0.0"), "unknown channel");
        foreach (var bad in new[] {
            "", "null", "[null]", "[{}]", "[{\"draft\":false,\"prerelease\":false}]",
            "[" + Release("01.0.1") + "]", list.Replace("x64", "arm64"),
            list.Replace("uploaded", "starter"), list.Replace("512", "0"),
            list.Replace("update-manifest.sig", "other.sig"),
            list.Replace("update-manifest.sig", "update-manifest.json"),
            "[" + stable.Replace("setup.exe", "portable.zip") + "," + Release("1.9.0") + "]"
        })
            Reject(() => GitHub.Select(bad, "stable", "1.0.0"), "invalid metadata " + bad);

        Check(GitHub.AssetHost(new Uri("https://release-assets.githubusercontent.com/a?token=x")),
              "release assets CDN");
        Check(GitHub.AssetHost(new Uri("https://objects.githubusercontent.com/a")), "objects CDN");
        foreach (var bad in new[] {
            "http://objects.githubusercontent.com/a", "https://objects.githubusercontent.com:8443/",
            "https://objects.githubusercontent.com.example.org/", "https://github.com/",
            "https://user@objects.githubusercontent.com/", "https://objects.githubusercontent.com/#x",
            "https://objects.githubusercontent.com@example.org/", "/local"
        })
            Check(!GitHub.AssetHost(new Uri(bad, UriKind.RelativeOrAbsolute)), "redirect " + bad);
    }

    static string Hash(byte[] bytes)
    {
        using (var sha = SHA256.Create())
            return BitConverter.ToString(sha.ComputeHash(bytes)).Replace("-", "").ToLowerInvariant();
    }

    static void Installer()
    {
        // Header only. No executable payload or process creation.
        byte[] bytes = new byte[512];
        bytes[0] = 0x4d; bytes[1] = 0x5a; bytes[0x3c] = 64;
        bytes[64] = 0x50; bytes[65] = 0x45; bytes[68] = 0x64; bytes[69] = 0x86;
        bytes[86] = 2; bytes[88] = 0x0b; bytes[89] = 2;
        using (var file = new MemoryStream(bytes))
        {
            string hash = Hash(bytes);
            Trust.VerifyFile(file, bytes.Length, hash);
            Check(file.Position == 0, "same handle rewound");
            Reject(() => Trust.VerifyFile(file, 513, hash), "truncated");
            bytes[511] = 1;
            Reject(() => Trust.VerifyFile(file, 512, hash), "substitution");
            foreach (int index in new[] { 0, 60, 64, 68, 86, 89 })
            {
                byte saved = bytes[index];
                bytes[index] = 0;
                Reject(() => Trust.VerifyFile(file, 512, Hash(bytes)), "header byte " + index);
                bytes[index] = saved;
            }
            bytes[87] = 0x20;
            Reject(() => Trust.VerifyFile(file, 512, Hash(bytes)), "DLL");
        }
    }

    public static void Main()
    {
        Versions();
        Discovery();
        Installer();
        Console.WriteLine("{0} offline update checks passed.", checks);
    }
}

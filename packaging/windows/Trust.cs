using System;
using System.Collections.Generic;
using System.IO;
using System.Reflection;
using System.Security.Cryptography;
using System.Text;
using System.Text.RegularExpressions;
using System.Web.Script.Serialization;
using Microsoft.Win32;

internal static class Trust
{
    const long MaxSize = 512L * 1024 * 1024;
    static Stream PublicKey() { return Assembly.GetExecutingAssembly().GetManifestResourceStream("trust"); }
    public static bool Configured { get { using (Stream key = PublicKey()) return key != null; } }

    static void Require(bool ok, string error)
    {
        if (!ok) throw new InvalidDataException(error);
    }

    public static long VerifyManifest(byte[] bytes, byte[] signature, string current,
                                      string channel, string version, out string hash)
    {
        Require(bytes.Length > 0 && bytes.Length <= 16384 && signature.Length <= 1024,
                "Unexpected manifest or signature size.");
        using (var key = PublicKey())
        {
            Require(key != null, "Update verification key unavailable.");
            using (var reader = new StreamReader(key))
            using (var rsa = new RSACryptoServiceProvider(
                new CspParameters(24) { Flags = CspProviderFlags.CreateEphemeralKey }))
            {
                rsa.FromXmlString(reader.ReadToEnd());
                Require(rsa.PublicOnly && rsa.KeySize >= 3072 && signature.Length == rsa.KeySize / 8 &&
                        rsa.VerifyData(bytes, "SHA256", signature), "Invalid update signature.");
            }
        }

        // Signed wire format is a flat JSON object. No escaped field names,
        // nested values, duplicate keys, alternate number syntax or extensions.
        string json = new UTF8Encoding(false, true).GetString(bytes);
        const string field = "\"[A-Za-z0-9]+\"\\s*:\\s*(?:\"[A-Za-z0-9+./_-]+\"|[1-9][0-9]*)";
        Require(Regex.IsMatch(json, @"\A\s*\{\s*" + field + @"(?:\s*,\s*" + field + @"){8}\s*\}\s*\z"),
                "Invalid update metadata.");
        var m = new JavaScriptSerializer().Deserialize<Dictionary<string, object>>(json);
        Require(m.Count == 9 && (string)m["repository"] == "Mai-kun/Koma" &&
                (string)m["arch"] == "x64" && (string)m["version"] == version &&
                SemVer.Compare(version, current) > 0 &&
                (string)m["installer"] == "Koma-" + version + "-windows-x64-setup.exe" &&
                Regex.IsMatch((string)m["revision"], @"\A[0-9a-f]{40}\z"), "Incompatible release.");
        bool preview = version.Split('+')[0].Contains("-");
        Require((channel == "preview" || (channel == "stable" && !preview)) &&
                (string)m["channel"] == (preview ? "preview" : "stable"), "Incorrect release channel.");
        // Environment.OSVersion can return a compatibility version on .NET Framework.
        int build;
        var installed = Registry.GetValue(@"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
                                          "CurrentBuildNumber", null) as string;
        Require(Environment.Is64BitOperatingSystem && Int32.TryParse(installed, out build) &&
                (int)m["minimumBuild"] >= 19041 && (int)m["minimumBuild"] <= build,
                "Unsupported Windows build.");
        hash = (string)m["sha256"];
        int size = (int)m["size"];
        Require(size >= 256 && size <= MaxSize && Regex.IsMatch(hash, @"\A[0-9a-f]{64}\z"),
                "Invalid installer hash or length.");
        return size;
    }

    // Keep this same read handle open, denying writes and deletion until
    // Windows has opened the verified executable for process creation.
    public static void VerifyFile(Stream file, long size, string hash)
    {
        Require(file.CanSeek && size >= 256 && size <= MaxSize && file.Length == size,
                "Incomplete installer.");
        file.Position = 0;
        using (var sha = SHA256.Create())
            Require(BitConverter.ToString(sha.ComputeHash(file)).Replace("-", "").ToLowerInvariant() == hash,
                    "Installer hash mismatch.");
        file.Position = 0;
        using (var r = new BinaryReader(file, Encoding.ASCII, true))
        {
            Require(r.ReadUInt16() == 0x5a4d, "Invalid installer.");
            file.Position = 0x3c;
            int pe = r.ReadInt32();
            Require(pe >= 64 && pe <= size - 26, "Invalid PE header.");
            file.Position = pe;
            Require(r.ReadUInt32() == 0x4550 && r.ReadUInt16() == 0x8664, "Expected x64 installer.");
            file.Position = pe + 22;
            Require((r.ReadUInt16() & 0x2002) == 2 && r.ReadUInt16() == 0x20b,
                    "Expected executable PE32+ image.");
        }
        file.Position = 0;
    }
}

using System;
using System.IO;
using System.Net;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using System.Web.Script.Serialization;

// Anonymous GitHub Releases transport. Asset integrity is verified separately.
internal static class GitHub
{
    const string Repo = "Mai-kun/Koma";
    const int JsonLimit = 4 * 1024 * 1024;
    const string Manifest = "update-manifest.json", Signature = "update-manifest.sig";
    const int ManifestLimit = 16384, SignatureLimit = 1024, SetupLimit = 512 * 1024 * 1024;
    public sealed class Release
    {
        public string tag_name { get; set; }
        public bool? draft { get; set; }
        public bool? prerelease { get; set; }
        public Asset[] assets { get; set; }
    }

    public sealed class Asset
    {
        public string name { get; set; }
        public string state { get; set; }
        public long size { get; set; }
    }

    static void CheckVersion(string version)
    {
        if (String.IsNullOrEmpty(version) || version.Length > 100 ||
            !Regex.IsMatch(version, @"\A[0-9A-Za-z.+-]+\z"))
            throw new InvalidDataException("Invalid release version.");
        SemVer.Compare(version, version);
    }

    static string[] Names(string version)
    {
        return new[] { "Koma-" + version + "-windows-x64-setup.exe", Manifest, Signature };
    }

    static int AssetLimit(string name)
    {
        return name == Manifest ? ManifestLimit : name == Signature ? SignatureLimit : SetupLimit;
    }

    static Release[] Parse(string json)
    {
        if (String.IsNullOrWhiteSpace(json) || json.Length > JsonLimit)
            throw new InvalidDataException("Invalid release list.");
        var parser = new JavaScriptSerializer { MaxJsonLength = JsonLimit, RecursionLimit = 20 };
        var rows = parser.Deserialize<Release[]>(json);
        if (rows == null || rows.Length > 100)
            throw new InvalidDataException("Invalid release list.");
        return rows;
    }

    static Release Choose(Release[] rows, string channel, string current, Release best)
    {
        if (channel != "stable" && channel != "preview")
            throw new InvalidDataException("Unknown update channel.");
        CheckVersion(current);
        foreach (var row in rows)
        {
            if (row == null || !row.draft.HasValue)
                throw new InvalidDataException("Invalid GitHub release.");
            if (row.draft.Value) continue;
            if (!row.prerelease.HasValue || String.IsNullOrEmpty(row.tag_name))
                throw new InvalidDataException("Incomplete GitHub release.");
            if (row.tag_name[0] != 'v') continue;
            var version = row.tag_name.Substring(1);
            CheckVersion(version);
            bool preview = version.Split('+')[0].Contains("-");
            if (preview != row.prerelease.Value || (preview && channel != "preview")) continue;
            if (SemVer.Compare(version, current) > 0 &&
                (best == null || SemVer.Compare(version, best.tag_name.Substring(1)) > 0))
                best = row;
        }
        return best;
    }

    static string Eligible(Release row)
    {
        if (row == null) return null;
        var version = row.tag_name.Substring(1);
        foreach (var name in Names(version))
        {
            int matches = 0;
            foreach (var asset in row.assets ?? new Asset[0])
            {
                if (asset == null || asset.name != name) continue;
                if (asset.state != "uploaded" || asset.size <= 0)
                    throw new InvalidDataException("Unfinished release asset: " + name);
                // The API is only a preflight. The signed manifest and downloaded
                // file still determine the exact installer length and identity.
                if (asset.size > AssetLimit(name) || (name == Signature && asset.size < 384) ||
                    (name != Manifest && name != Signature && asset.size < 256))
                    throw new InvalidDataException("Invalid release asset size: " + name);
                matches++;
            }
            if (matches != 1) throw new InvalidDataException("Missing or duplicate asset: " + name);
        }
        return version;
    }

    public static string Select(string json, string channel, string current)
    {
        return Eligible(Choose(Parse(json), channel, current, null));
    }

    internal static Uri ReleasePage(int page)
    {
        if (page < 1 || page > 4) throw new InvalidDataException("Unexpected release page.");
        return new Uri("https://api.github.com/repos/" + Repo + "/releases?per_page=100&page=" + page);
    }

    public static string Latest(string channel, string current)
    {
        Release best = null;
        for (int page = 1; page <= 4; page++)
        {
            using (var buffer = new MemoryStream())
            {
                Read(ReleasePage(page), false, buffer, JsonLimit, null);
                var rows = Parse(new UTF8Encoding(false, true).GetString(buffer.ToArray()));
                best = Choose(rows, channel, current, best);
                if (rows.Length < 100) return Eligible(best);
            }
        }
        throw new InvalidDataException("Release list exceeds the supported page limit.");
    }

    internal static Uri AssetUri(string version, string name)
    {
        CheckVersion(version);
        if (Array.IndexOf(Names(version), name) < 0)
            throw new InvalidDataException("Unexpected release asset.");
        return new Uri("https://github.com/" + Repo + "/releases/download/v" +
                       Uri.EscapeDataString(version) + "/" + Uri.EscapeDataString(name));
    }

    public static void Fetch(string version, string name, Stream output, long limit, Action<long> progress)
    {
        if (limit <= 0 || limit > AssetLimit(name))
            throw new InvalidDataException("Unexpected release asset limit.");
        Read(AssetUri(version, name), true, output, limit, progress);
    }

    internal static bool AssetHost(Uri uri)
    {
        return uri.IsAbsoluteUri && uri.Scheme == "https" && uri.IsDefaultPort &&
               uri.UserInfo.Length == 0 && uri.Fragment.Length == 0 &&
               (uri.Host == "release-assets.githubusercontent.com" ||
                uri.Host == "objects.githubusercontent.com");
    }

    static void Read(Uri uri, bool asset, Stream output, long limit, Action<long> progress)
    {
        ServicePointManager.SecurityProtocol = SecurityProtocolType.Tls12;
        for (int hop = 0; hop <= 2; hop++)
        {
            var request = WebRequest.CreateHttp(uri);
            request.UserAgent = "Koma-Update";
            request.AllowAutoRedirect = false;
            request.Timeout = request.ReadWriteTimeout = 15000;
            request.Accept = asset ? "application/octet-stream" : "application/vnd.github+json";
            if (!asset) request.Headers["X-GitHub-Api-Version"] = "2026-03-10";
            try
            {
                using (var timer = new Timer(_ => request.Abort(), null,
                           limit > JsonLimit ? 300000 : 30000, Timeout.Infinite))
                using (var response = (HttpWebResponse)request.GetResponse())
                {
                    if (asset && response.StatusCode == HttpStatusCode.Found)
                    {
                        Uri next;
                        if (!Uri.TryCreate(response.Headers["Location"], UriKind.Absolute, out next)
                            || !AssetHost(next)) throw new InvalidDataException("Unsafe asset redirect.");
                        uri = next;
                        continue;
                    }
                    if (response.StatusCode != HttpStatusCode.OK || response.ContentLength > limit)
                        throw new InvalidDataException("Unexpected HTTP status or size.");
                    using (var stream = response.GetResponseStream())
                    {
                        byte[] bytes = new byte[65536];
                        long total = 0;
                        int count;
                        while ((count = stream.Read(bytes, 0, bytes.Length)) > 0)
                        {
                            total += count;
                            if (total > limit) throw new InvalidDataException("Asset too large.");
                            output.Write(bytes, 0, count);
                            if (progress != null) progress(total);
                        }
                        if (total == 0 || (response.ContentLength >= 0 && total != response.ContentLength))
                            throw new EndOfStreamException("Incomplete response.");
                        return;
                    }
                }
            }
            catch (WebException e)
            {
                using (var error = e.Response as HttpWebResponse)
                {
                    if (error == null) throw new IOException("GitHub connection failed: " + e.Status);
                    int code = (int)error.StatusCode;
                    if (code == 404) throw new IOException("Repository private or release unavailable.");
                    if (code == 429 || code == 403)
                        throw new IOException("GitHub access denied or rate limited. Retry later.");
                    throw new IOException("GitHub HTTP error " + code);
                }
            }
        }
        throw new IOException("Too many asset redirects.");
    }
}

using System;
using System.Text.RegularExpressions;

// Compare numeric strings by length first, including unbounded prerelease numbers.
internal static class SemVer {
    static readonly Regex Format = new Regex(@"\A(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?\z");
    static bool Numeric(string s) { return Regex.IsMatch(s, @"\A[0-9]+\z"); }
    static string[] Parse(string version) {
        if (String.IsNullOrEmpty(version) || version.Length > 128) throw new FormatException("Invalid version");
        Match m = Format.Match(version);
        if (!m.Success) throw new FormatException("Invalid version");
        string[] fields = version.Split('+')[0].Split(new[]{'-'},2);
        if (fields.Length == 1) return fields[0].Split('.');
        string[] parts = (fields[0]+"."+fields[1]).Split('.');
        foreach(string part in parts)
            if (part.Length > 1 && part[0]=='0' && Numeric(part)) throw new FormatException("Leading zero");
        return parts;
    }
    public static int Compare(string a,string b) {
        string[] x=Parse(a), y=Parse(b);
        for(int i=0;i<Math.Min(x.Length,y.Length);i++) {
            bool nx=Numeric(x[i]),ny=Numeric(y[i]);
            if (nx!=ny) return nx ? -1 : 1;
            if (nx && x[i].Length!=y[i].Length) return x[i].Length.CompareTo(y[i].Length);
            int c=String.CompareOrdinal(x[i],y[i]);
            if(c!=0) return c;
        }
        if(x.Length==y.Length) return 0;
        if(x.Length==3 || y.Length==3) return x.Length==3 ? 1 : -1;
        return x.Length.CompareTo(y.Length);
    }
}

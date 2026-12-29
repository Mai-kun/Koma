// One bounded operation per invocation. The parent owns cancellation and shutdown.
using System;
using System.IO;
using System.Diagnostics;
using System.Reflection;
using System.Text;
using System.Text.RegularExpressions;
using System.Windows.Forms;

internal static class Update {
    static readonly string Home = Environment.GetEnvironmentVariable("KOMA_HOME") ??
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),"Koma");
    static readonly string Cache = Path.Combine(Home,"Updates");
    static string channel, current, version;

    static void CheckDirectory(string dir) {
        if (!Regex.IsMatch(Home, @"\A[A-Za-z]:[\\/]"))
            throw new InvalidDataException("A local absolute update directory is required.");
        for(var d=new DirectoryInfo(dir);d!=null;d=d.Parent)
            if (d.Exists && (d.Attributes & FileAttributes.ReparsePoint)!=0)
                throw new InvalidDataException("Linked update directory");
    }

    // Only retire expired package names in our private cache. Do not follow links
    // or remove unrelated files. Windows denies deletion of an active transfer.
    static void Expire() {
        CheckDirectory(Cache);
        if (!Directory.Exists(Cache)) return;
        foreach(var dir in Directory.EnumerateDirectories(Cache)) {
            if (!Regex.IsMatch(Path.GetFileName(dir),@"\A[a-f0-9]{32}\z")) continue;
            try {
                CheckDirectory(dir);
                if (Directory.GetLastWriteTimeUtc(dir)>DateTime.UtcNow.AddDays(-2)) continue;
                foreach(string name in new[]{"setup.part","setup.exe"}) {
                    string path=Path.Combine(dir,name);
                    if(File.Exists(path) && (File.GetAttributes(path)&FileAttributes.ReparsePoint)==0)
                        File.Delete(path);
                }
                Directory.Delete(dir,false);
            } catch(IOException) {} catch(UnauthorizedAccessException) {}
        }
    }

    static byte[] Fetch(string name, int max) {
        using (var buffer = new MemoryStream()) {
            GitHub.Fetch(version,name,buffer,max,null);
            return buffer.ToArray();
        }
    }

    static void Check(bool download, string wanted) {
        Expire();
        version=GitHub.Latest(channel,current);
        if(version==null) { Console.WriteLine("current"); return; }
        if(download && version!=wanted) throw new InvalidDataException("Release changed. Check again.");
        var metadata=Fetch("update-manifest.json",16384);
        var signature=Fetch("update-manifest.sig",1024);
        string hash;
        long size=Trust.VerifyManifest(metadata,signature,current,channel,version,out hash);
        if(!download) {Console.WriteLine("available "+version); return;}
        string id=Guid.NewGuid().ToString("N");
        string dir=Directory.CreateDirectory(Path.Combine(Cache,id)).FullName;
        CheckDirectory(dir);
        string tmp=Path.Combine(dir,"setup.part");
        try {
            int percent=-1;
            using(var output = new FileStream(tmp,FileMode.CreateNew,FileAccess.ReadWrite,FileShare.None)) {
                GitHub.Fetch(version,"Koma-"+version+"-windows-x64-setup.exe",output,size,n=>{
                    int next=(int)(n*100/size);
                    if(next!=percent) {percent=next;Console.WriteLine("progress "+next);}
                });
                output.Flush(true);
                Console.WriteLine("verifying");
                Trust.VerifyFile(output,size,hash);
            }
            File.Move(tmp,Path.Combine(dir,"setup.exe"));
            Console.WriteLine("ready "+id+" "+Convert.ToBase64String(metadata)+" "+Convert.ToBase64String(signature));
        } finally {
            if(File.Exists(tmp)) File.Delete(tmp);
        }
    }

    // Keep the initiating window open if a second instance would block the swap.
    // Setup checks exclusive file access again after both initiating processes exit.
    static void CheckInstances(string app, int owner) {
        string exe=Path.Combine(app,"Koma.exe");
        var running=Process.GetProcessesByName("Koma");
        try {
            foreach(var p in running) {
                if(p.Id==owner) continue;
                try {
                    if(!String.Equals(p.MainModule.FileName,exe,StringComparison.OrdinalIgnoreCase)) continue;
                } catch(InvalidOperationException) { continue; } // Already exited.
                catch(System.ComponentModel.Win32Exception) {
                    if(p.HasExited) continue;
                    throw new IOException("Could not verify running Koma instances.");
                }
                throw new IOException("Close other Koma windows first.");
            }
        } finally {
            foreach(var p in running) p.Dispose();
        }
    }

    static void Install(string[] args) {
        int owner;
        if(args.Length!=8 || !int.TryParse(args[7],out owner) || owner<=0) throw new InvalidDataException();
        version=args[3];
        if(!Regex.IsMatch(args[4],@"\A[a-f0-9]{32}\z")) throw new InvalidDataException();
        string hash;
        long size=Trust.VerifyManifest(Convert.FromBase64String(args[5]),Convert.FromBase64String(args[6]),current,channel,version,out hash);
        string dir=Path.Combine(Cache,args[4]);
        CheckDirectory(dir);
        string path=Path.Combine(dir,"setup.exe");
        if ((File.GetAttributes(path)&FileAttributes.ReparsePoint)!=0) throw new InvalidDataException();
        string options="--silent --wait-pid "+owner;
#if UPDATE_TEST
        string root=Environment.GetEnvironmentVariable("KOMA_TEST_INSTALL");
        if(String.IsNullOrEmpty(root) || Path.GetFullPath(root)!=root || !Directory.Exists(root))
            throw new InvalidDataException("Expected an isolated setup test root.");
        string app=Path.Combine(root,"Koma");
        options+=" --test-root \""+root.TrimEnd('\\')+"\"";
#else
        string app=Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),"Programs","Koma");
        if(!String.Equals(Path.GetDirectoryName(Assembly.GetExecutingAssembly().Location),app,StringComparison.OrdinalIgnoreCase)
             || !File.Exists(Path.Combine(app,".koma-install.json"))) throw new IOException("Install Koma first.");
#endif
        using(var file = new FileStream(path,FileMode.Open,FileAccess.Read,FileShare.Read)) {
            Trust.VerifyFile(file,size,hash);
            if(args[0]=="verify") {
                CheckInstances(app,owner);
                Console.WriteLine("verified");
                return;
            }
            if(args[0]=="restart") options+=" --restart";
            // Setup waits until both the application and this in-place helper release their files.
            options+=" --wait-helper "+Process.GetCurrentProcess().Id;
            using(var setup=Process.Start(new ProcessStartInfo(path,options){UseShellExecute=false,WorkingDirectory=dir})) {
                if(setup==null) throw new IOException("Windows could not start Koma Setup.");
#if UPDATE_TEST
                Console.WriteLine("setup "+setup.Id);
#endif
            }
        }
    }

    static int Main(string[] args) {
        try {
            if(!Trust.Configured) throw new InvalidOperationException("Update signing identity unavailable.");
            current=args[1];channel=args[2];
            switch(args[0]) {
                case "verify": case "install": case "restart": Install(args); break;
                case "check": case "download": Check(args[0]=="download",args.Length>3 ? args[3] : null); break;
                default: throw new InvalidDataException("Unknown update operation.");
            }
            return 0;
        }catch(Exception e) {
            if(args.Length>0 && (args[0]=="install" || args[0]=="restart")) {
#if !UPDATE_TEST
                MessageBox.Show(e.Message,"Koma Update",MessageBoxButtons.OK,MessageBoxIcon.Error);
#endif
            }
            Console.WriteLine("error "+e.Message.Replace('\r',' ').Replace('\n',' '));
            return 1;
        }
    }
}

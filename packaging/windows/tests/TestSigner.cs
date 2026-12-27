using System;
using System.IO;
using System.Security.Cryptography;
using System.Text;

class TestSigner
{
    static void Main(string[] args)
    {
        if (args.Length < 2 || Directory.Exists(args[0]))
            throw new ArgumentException("Expected NEW_OUTPUT_DIR manifest.json [more.json ...]");
        Directory.CreateDirectory(args[0]);
        using (var rsa = new RSACryptoServiceProvider(3072,
            new CspParameters(24) { Flags = CspProviderFlags.CreateEphemeralKey }))
        {
            File.WriteAllText(Path.Combine(args[0], "public.xml"), rsa.ToXmlString(false), Encoding.ASCII);
            for (int i = 1; i < args.Length; i++)
            {
                var name = Path.GetFileNameWithoutExtension(args[i]) + ".sig";
                var signature = rsa.SignData(File.ReadAllBytes(args[i]), "SHA256");
                using (var output = new FileStream(Path.Combine(args[0], name), FileMode.CreateNew))
                    output.Write(signature, 0, signature.Length);
            }
        }
    }
}

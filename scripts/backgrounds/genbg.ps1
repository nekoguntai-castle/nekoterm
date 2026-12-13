# Renders the mesh-gradient bases of the built-in backgrounds (no external images). Windows PowerShell 5.1 (System.Drawing).
param([int]$W = 5120, [int]$H = 2880, [string]$Out = (Join-Path $PSScriptRoot 'out'))
Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @"
using System; using System.Drawing; using System.Drawing.Imaging; using System.Runtime.InteropServices;
public static class Mesh {
  // blobs: x,y (0..1), radius (0..1 of width), r,g,b
  public static void Render(string path, int W, int H, double[] baseRgb, double[] blobs, double warp, double freq, int seed) {
    var bmp = new Bitmap(W, H, PixelFormat.Format24bppRgb);
    var data = bmp.LockBits(new Rectangle(0,0,W,H), ImageLockMode.WriteOnly, PixelFormat.Format24bppRgb);
    var buf = new byte[data.Stride * H];
    var rnd = new Random(seed);
    int n = blobs.Length / 6;
    for (int y = 0; y < H; y++) {
      double v = (double)y / W;
      for (int x = 0; x < W; x++) {
        double u = (double)x / W;
        double wu = u + warp * Math.Sin(v * freq + 1.3) + 0.5*warp*Math.Sin(v*freq*2.3 + u*3.1);
        double wv = v + warp * Math.Cos(u * freq * 0.8 + 0.7) + 0.5*warp*Math.Cos(u*freq*1.7 - v*2.2);
        double r = baseRgb[0]*0.35, g = baseRgb[1]*0.35, b = baseRgb[2]*0.35, sw = 0.35;
        for (int i = 0; i < n; i++) {
          double dx = wu - blobs[i*6], dy = wv - blobs[i*6+1], rad = blobs[i*6+2];
          double w = Math.Exp(-(dx*dx+dy*dy)/(rad*rad));
          w = w*w*1.0 + w*0.15;
          r += w*blobs[i*6+3]; g += w*blobs[i*6+4]; b += w*blobs[i*6+5]; sw += w;
        }
        r/=sw; g/=sw; b/=sw;
        // vignette
        double cx = (double)x/W - 0.5, cy = (double)y/H - 0.5;
        double vig = 1.0 - 0.35*(cx*cx+cy*cy)*2.0;
        double grain = (rnd.NextDouble()-0.5)*7.0;
        int o = y*data.Stride + x*3;
        buf[o]   = Clamp(b*vig + grain);
        buf[o+1] = Clamp(g*vig + grain);
        buf[o+2] = Clamp(r*vig + grain);
      }
    }
    Marshal.Copy(buf, 0, data.Scan0, buf.Length);
    bmp.UnlockBits(data);
    bmp.Save(path, ImageFormat.Png); bmp.Dispose();
  }
  static byte Clamp(double c) { return (byte)Math.Max(0, Math.Min(255, Math.Round(c))); }
}
"@
New-Item -ItemType Directory -Force $Out | Out-Null; $out = (Resolve-Path $Out).Path
# aurora: night violet with magenta, cyan, amber
[Mesh]::Render("$out\aurora.png", $W, $H, @(14,10,40), @(
  0.18,0.20,0.28, 236,72,153,
  0.78,0.18,0.30, 56,189,248,
  0.55,0.55,0.25, 124,58,237,
  0.12,0.62,0.22, 251,146,60,
  0.92,0.60,0.20, 99,102,241), 0.06, 5.0, 1)
# lagoon: deep teal, mint, blue
[Mesh]::Render("$out\lagoon.png", $W, $H, @(6,22,38), @(
  0.20,0.25,0.30, 20,184,166,
  0.80,0.15,0.28, 59,130,246,
  0.55,0.55,0.24, 16,80,120,
  0.10,0.60,0.20, 134,239,172,
  0.90,0.58,0.22, 14,165,233), 0.07, 4.0, 2)
# ember: sunset coral, pink, plum
[Mesh]::Render("$out\ember.png", $W, $H, @(30,10,30), @(
  0.20,0.15,0.30, 251,113,133,
  0.75,0.20,0.30, 249,115,22,
  0.50,0.55,0.26, 126,34,206,
  0.10,0.60,0.20, 250,204,21,
  0.92,0.58,0.22, 219,39,119), 0.05, 6.0, 3)
# dawn: light pastel (for the light theme)
[Mesh]::Render("$out\dawn.png", $W, $H, @(235,232,245), @(
  0.18,0.20,0.30, 196,181,253,
  0.80,0.18,0.30, 165,243,252,
  0.52,0.55,0.26, 251,207,232,
  0.10,0.62,0.22, 254,215,170,
  0.90,0.60,0.22, 191,219,254), 0.06, 5.0, 4)
"done"

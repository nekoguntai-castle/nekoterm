using System;
using System.Collections.Generic;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;

// Generated backgrounds, second set: Japanese patterns, minimal and abstract designs.
// Everything is drawn from code; sizes scale with the width (designed at 2560 px wide).
public static class Gen
{
    static int W, H; static float S;

    static Color C(string hex, int a = 255)
    {
        int v = Convert.ToInt32(hex.TrimStart('#'), 16);
        return Color.FromArgb(a, (v >> 16) & 255, (v >> 8) & 255, v & 255);
    }

    static Graphics G(Bitmap b)
    {
        var g = Graphics.FromImage(b);
        g.SmoothingMode = SmoothingMode.AntiAlias;
        g.CompositingQuality = CompositingQuality.HighQuality;
        g.InterpolationMode = InterpolationMode.HighQualityBicubic;
        g.PixelOffsetMode = PixelOffsetMode.HighQuality;
        return g;
    }

    static void VGrad(Graphics g, string top, string bottom)
    {
        using (var br = new LinearGradientBrush(new Rectangle(0, -1, W, H + 2), C(top), C(bottom), 90f))
            g.FillRectangle(br, 0, 0, W, H);
    }

    static void VGrad3(Graphics g, string a, string b, string c, float mid = 0.5f)
    {
        using (var br = new LinearGradientBrush(new Rectangle(0, -1, W, H + 2), C(a), C(c), 90f))
        {
            var blend = new ColorBlend(3);
            blend.Colors = new[] { C(a), C(b), C(c) };
            blend.Positions = new[] { 0f, mid, 1f };
            br.InterpolationColors = blend;
            g.FillRectangle(br, 0, 0, W, H);
        }
    }

    static readonly List<float[]> glows = new List<float[]>();

    // Soft light, applied per pixel (with the grain) so it never bands.
    static void Glow(Graphics g, float cx, float cy, float r, Color col)
    {
        glows.Add(new[] { cx, cy, r, col.R, col.G, col.B, col.A / 255f });
    }

    static void ApplyGlows(Bitmap bmp)
    {
        if (glows.Count == 0) return;
        var list = glows.ToArray(); glows.Clear();
        Pixels(bmp, (int x, int y, ref double r, ref double g, ref double b) =>
        {
            foreach (var q in list)
            {
                double dx = x - q[0], dy = y - q[1];
                double d = Math.Sqrt(dx * dx + dy * dy) / q[2];
                if (d >= 1) continue;
                double f = (1 - d) * (1 - d) * q[6];
                r += (q[3] - r) * f; g += (q[4] - g) * f; b += (q[5] - b) * f;
            }
        });
    }

    static void Vignette(Graphics g, int alpha)
    {
        using (var path = new GraphicsPath())
        {
            path.AddEllipse(-W * 0.25f, -H * 0.35f, W * 1.5f, H * 1.7f);
            using (var br = new PathGradientBrush(path))
            {
                br.CenterColor = Color.FromArgb(0, 0, 0, 0);
                br.SurroundColors = new[] { Color.FromArgb(alpha, 0, 0, 0) };
                var blend = new Blend(3);
                blend.Factors = new[] { 1f, 0.35f, 0f };
                blend.Positions = new[] { 0f, 0.35f, 1f };
                br.Blend = blend;
                g.FillRectangle(br, 0, 0, W, H);
            }
        }
        // corners outside the ellipse
    }

    // ---- per-pixel helpers -------------------------------------------------------------
    delegate void PixelFn(int x, int y, ref double r, ref double gg, ref double b);

    static void Pixels(Bitmap bmp, PixelFn f)
    {
        var data = bmp.LockBits(new Rectangle(0, 0, W, H), ImageLockMode.ReadWrite, PixelFormat.Format24bppRgb);
        var buf = new byte[data.Stride * H];
        Marshal.Copy(data.Scan0, buf, 0, buf.Length);
        System.Threading.Tasks.Parallel.For(0, H, y =>
        {
            for (int x = 0; x < W; x++)
            {
                int o = y * data.Stride + x * 3;
                double b = buf[o], gg = buf[o + 1], r = buf[o + 2];
                f(x, y, ref r, ref gg, ref b);
                buf[o] = Clamp(b); buf[o + 1] = Clamp(gg); buf[o + 2] = Clamp(r);
            }
        });
        Marshal.Copy(buf, 0, data.Scan0, buf.Length);
        bmp.UnlockBits(data);
    }

    static byte Clamp(double c) { return (byte)Math.Max(0, Math.Min(255, Math.Round(c))); }

    static uint Hash(int x, int y, int seed)
    {
        unchecked
        {
            uint h = (uint)(x * 374761393 + y * 668265263 + seed * 144269504);
            h = (h ^ (h >> 13)) * 1274126177u;
            return h ^ (h >> 16);
        }
    }

    static double Rand(int x, int y, int seed) { return (Hash(x, y, seed) & 0xffffff) / 16777216.0; }

    static double Smooth(double t) { return t * t * (3 - 2 * t); }

    static double Noise(double x, double y, int seed)
    {
        int xi = (int)Math.Floor(x), yi = (int)Math.Floor(y);
        double xf = x - xi, yf = y - yi;
        double a = Rand(xi, yi, seed), b = Rand(xi + 1, yi, seed), c = Rand(xi, yi + 1, seed), d = Rand(xi + 1, yi + 1, seed);
        double u = Smooth(xf), v = Smooth(yf);
        return a + (b - a) * u + (c - a) * v + (a - b - c + d) * u * v;
    }

    static double Fbm(double x, double y, int seed, int oct = 5)
    {
        double sum = 0, amp = 0.5, f = 1, norm = 0;
        for (int i = 0; i < oct; i++) { sum += amp * Noise(x * f, y * f, seed + i * 17); norm += amp; amp *= 0.5; f *= 2.03; }
        return sum / norm;
    }

    static void Grain(Bitmap bmp, double amount, int seed)
    {
        ApplyGlows(bmp);
        Pixels(bmp, (int x, int y, ref double r, ref double g, ref double b) =>
        {
            double n = (Rand(x, y, seed) - 0.5) * amount;
            r += n; g += n; b += n;
        });
    }

    static Color Lerp(Color a, Color b, double t)
    {
        t = Math.Max(0, Math.Min(1, t));
        return Color.FromArgb(255, (int)(a.R + (b.R - a.R) * t), (int)(a.G + (b.G - a.G) * t), (int)(a.B + (b.B - a.B) * t));
    }

    static Color Ramp(double t, params string[] stops)
    {
        t = Math.Max(0, Math.Min(0.99999, t)) * (stops.Length - 1);
        int i = (int)t;
        return Lerp(C(stops[i]), C(stops[i + 1]), t - i);
    }

    // ---- entry ----------------------------------------------------------------------------
    public static void Render(string name, int w, int h, string path)
    {
        W = w; H = h; S = w / 2560f;
        var bmp = new Bitmap(W, H, PixelFormat.Format24bppRgb);
        switch (name)
        {
            case "seigaiha": Seigaiha(bmp); break;
            case "asanoha": Asanoha(bmp); break;
            case "shippo": Shippo(bmp); break;
            case "kikko": Kikko(bmp); break;
            case "ichimatsu": Ichimatsu(bmp); break;
            case "sakura": Sakura(bmp); break;
            case "fuji": Fuji(bmp); break;
            case "enso": Enso(bmp); break;
            case "horizon": Horizon(bmp); break;
            case "dunes": Dunes(bmp); break;
            case "moon": Moon(bmp); break;
            case "contours": Contours(bmp); break;
            case "graphite": Graphite(bmp); break;
            case "dots": Dots(bmp); break;
            case "bokeh": Bokeh(bmp); break;
            case "lowpoly": LowPoly(bmp); break;
            case "flow": Flow(bmp); break;
            case "marble": Marble(bmp); break;
            case "prism": Prism(bmp); break;
            case "borealis": Borealis(bmp); break;
            case "sakura-branch": SakuraBranch(bmp); break;
            case "sakura-moon": SakuraMoon(bmp); break;
            case "sakura-hills": SakuraHills(bmp); break;
            case "sakura-mist": SakuraMist(bmp); break;
            case "sakura-lake": SakuraLake(bmp); break;
            case "sakura-waves": SakuraWaves(bmp); break;
            default: throw new ArgumentException("unknown design " + name);
        }
        bmp.Save(path, ImageFormat.Png);
        bmp.Dispose();
    }

    // ---- Japanese patterns ---------------------------------------------------------------

    // Seigaiha: overlapping wave scales, pale lines on indigo, lighter toward the top.
    static void Seigaiha(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            float R = 96 * S;
            Color line = C("#d6e2f0");
            int rows = (int)(H / (R * 0.5f)) + 4;
            for (int j = -2; j < rows; j++)
            {
                float cy = j * R * 0.5f;
                float off = (j % 2 == 0) ? 0 : R;
                double t = Math.Max(0, Math.Min(1, cy / H));
                Color fill = Lerp(C("#22385f"), C("#101b33"), t);
                for (float cx = -2 * R + off; cx < W + 2 * R; cx += 2 * R)
                {
                    using (var br = new SolidBrush(fill)) g.FillEllipse(br, cx - R, cy - R, 2 * R, 2 * R);
                    for (int k = 0; k < 4; k++)
                    {
                        float rr = R * (1f - k * 0.22f);
                        int a = (int)(150 - 70 * t) - k * 12;
                        using (var p = new Pen(Color.FromArgb(Math.Max(30, a), line), 2.4f * S))
                            g.DrawArc(p, cx - rr, cy - rr, 2 * rr, 2 * rr, 180, 180);
                    }
                }
            }
            Glow(g, W * 0.78f, H * 0.18f, W * 0.45f, Color.FromArgb(28, 200, 220, 255));
            Vignette(g, 120);
        }
        Grain(bmp, 6, 21);
    }

    // Asanoha: hemp-leaf star lattice, muted gold on deep green.
    static void Asanoha(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad(g, "#24412f", "#14261c");
            float a = 150 * S, hgt = a * (float)Math.Sqrt(3) / 2;
            using (var p = new Pen(C("#d9c38c", 120), 2.0f * S))
            {
                for (int row = -1; row * hgt < H + hgt; row++)
                {
                    float y0 = row * hgt, xoff = (row % 2 == 0) ? 0 : a / 2;
                    for (float x0 = -a + xoff; x0 < W + a; x0 += a)
                    {
                        // upward triangle (x0,y0+h) (x0+a,y0+h) (x0+a/2,y0)
                        PointF A = new PointF(x0, y0 + hgt), B = new PointF(x0 + a, y0 + hgt), T = new PointF(x0 + a / 2, y0);
                        PointF c1 = new PointF((A.X + B.X + T.X) / 3, (A.Y + B.Y + T.Y) / 3);
                        g.DrawPolygon(p, new[] { A, B, T });
                        g.DrawLine(p, c1, A); g.DrawLine(p, c1, B); g.DrawLine(p, c1, T);
                        // downward triangle (x0+a/2,y0) (x0+3a/2,y0) (x0+a,y0+h)
                        PointF D = new PointF(x0 + a / 2, y0), E = new PointF(x0 + 1.5f * a, y0), F = new PointF(x0 + a, y0 + hgt);
                        PointF c2 = new PointF((D.X + E.X + F.X) / 3, (D.Y + E.Y + F.Y) / 3);
                        g.DrawLine(p, c2, D); g.DrawLine(p, c2, E); g.DrawLine(p, c2, F);
                    }
                }
            }
            Glow(g, W * 0.25f, H * 0.3f, W * 0.5f, Color.FromArgb(45, 220, 235, 190));
            Vignette(g, 130);
        }
        Grain(bmp, 6, 22);
    }

    // Shippo: interlocking circles, gold on navy.
    static void Shippo(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad(g, "#16233f", "#0c1426");
            float r = 88 * S, R = r * 1.41421f;
            using (var p = new Pen(C("#d8b25f", 140), 2.2f * S))
            {
                for (float y = -2 * r; y < H + 2 * r; y += 2 * r)
                    for (float x = -2 * r; x < W + 2 * r; x += 2 * r)
                    {
                        g.DrawEllipse(p, x - R, y - R, 2 * R, 2 * R);
                        g.DrawEllipse(p, x + r - R, y + r - R, 2 * R, 2 * R);
                    }
            }
            Glow(g, W * 0.7f, H * 0.65f, W * 0.5f, Color.FromArgb(30, 255, 210, 140));
            Vignette(g, 140);
        }
        Grain(bmp, 6, 23);
    }

    // Kikko: tortoise-shell hexagons, double lines, warm sand on oxblood.
    static void Kikko(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad(g, "#4a2226", "#2a1215");
            float R = 92 * S, dx = R * 1.5f, dy = R * (float)Math.Sqrt(3);
            using (var p1 = new Pen(C("#e8c39a", 120), 2.2f * S))
            using (var p2 = new Pen(C("#e8c39a", 60), 1.6f * S))
            {
                int col = 0;
                for (float x = -R; x < W + 2 * R; x += dx, col++)
                {
                    float yoff = (col % 2 == 0) ? 0 : dy / 2;
                    for (float y = -dy + yoff; y < H + dy; y += dy)
                    {
                        g.DrawPolygon(p1, Hex(x, y, R * 0.94f));
                        g.DrawPolygon(p2, Hex(x, y, R * 0.72f));
                    }
                }
            }
            Glow(g, W * 0.5f, H * 0.4f, W * 0.55f, Color.FromArgb(40, 255, 200, 170));
            Vignette(g, 140);
        }
        Grain(bmp, 6, 24);
    }

    static PointF[] Hex(float cx, float cy, float r)
    {
        var pts = new PointF[6];
        for (int i = 0; i < 6; i++)
        {
            double a = Math.PI / 3 * i;
            pts[i] = new PointF(cx + r * (float)Math.Cos(a), cy + r * (float)Math.Sin(a));
        }
        return pts;
    }

    // Ichimatsu: quiet checkerboard in two close tones of sage, soft light from the top left.
    static void Ichimatsu(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            float a = 160 * S;
            Color c1 = C("#55675a"), c2 = C("#4a5b4f");
            for (int j = 0; j * a < H; j++)
                for (int i = 0; i * a < W; i++)
                    using (var br = new SolidBrush(((i + j) % 2 == 0) ? c1 : c2))
                        g.FillRectangle(br, i * a, j * a, a + 1, a + 1);
            Glow(g, W * 0.15f, H * 0.1f, W * 0.8f, Color.FromArgb(70, 245, 240, 220));
            Vignette(g, 150);
        }
        Grain(bmp, 6, 25);
    }

    // Sakura: falling petals over a dusk gradient.
    static void Sakura(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad3(g, "#2a1e3f", "#7a4a74", "#e9a6b8", 0.6f);
            Glow(g, W * 0.72f, H * 0.95f, W * 0.55f, Color.FromArgb(70, 255, 220, 200));
            Petals(g, 320, 5, 13, 7, 0f, 1f);
            Vignette(g, 90);
        }
        Grain(bmp, 5, 26);
    }

    static GraphicsPath Petal(float s)
    {
        var p = new GraphicsPath();
        // teardrop with a small notch at the wide end
        p.AddBezier(0, 0, -0.55f * s, -0.35f * s, -0.45f * s, -0.95f * s, -0.12f * s, -1.0f * s);
        p.AddLine(-0.12f * s, -1.0f * s, 0, -0.86f * s);
        p.AddLine(0, -0.86f * s, 0.12f * s, -1.0f * s);
        p.AddBezier(0.12f * s, -1.0f * s, 0.45f * s, -0.95f * s, 0.55f * s, -0.35f * s, 0, 0);
        p.CloseFigure();
        return p;
    }

    // Fuji: flat layered landscape, a red sun, mist.
    static void Fuji(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad3(g, "#f3e6d3", "#f1cfb4", "#e7b49b", 0.7f);
            using (var br = new SolidBrush(C("#d9483b"))) g.FillEllipse(br, W * 0.62f, H * 0.14f, W * 0.15f, W * 0.15f);
            // mountain
            float base_ = H * 0.78f, peakX = W * 0.42f, peakY = H * 0.24f;
            using (var m = new GraphicsPath())
            {
                m.AddBezier(-W * 0.1f, base_, W * 0.12f, base_ - H * 0.05f, peakX - W * 0.14f, peakY + H * 0.14f, peakX - W * 0.035f, peakY);
                m.AddLine(peakX - W * 0.035f, peakY, peakX + W * 0.035f, peakY);
                m.AddBezier(peakX + W * 0.035f, peakY, peakX + W * 0.14f, peakY + H * 0.14f, W * 0.72f, base_ - H * 0.05f, W * 1.1f, base_);
                m.AddLine(W * 1.1f, base_, W * 1.1f, H); m.AddLine(W * 1.1f, H, -W * 0.1f, H);
                m.CloseFigure();
                using (var br = new LinearGradientBrush(new RectangleF(0, peakY, W, base_ - peakY + 1), C("#3e4f73"), C("#6a7b9c"), 90f)) g.FillPath(br, m);
            }
            using (var snow = new GraphicsPath())
            {
                float sy = peakY + H * 0.1f;
                snow.AddLine(peakX - W * 0.035f, peakY, peakX + W * 0.035f, peakY);
                snow.AddLine(peakX + W * 0.035f, peakY, peakX + W * 0.085f, sy);
                snow.AddLine(peakX + W * 0.085f, sy, peakX + W * 0.05f, sy - H * 0.02f);
                snow.AddLine(peakX + W * 0.05f, sy - H * 0.02f, peakX + W * 0.02f, sy + H * 0.01f);
                snow.AddLine(peakX + W * 0.02f, sy + H * 0.01f, peakX - W * 0.015f, sy - H * 0.025f);
                snow.AddLine(peakX - W * 0.015f, sy - H * 0.025f, peakX - W * 0.05f, sy);
                snow.AddLine(peakX - W * 0.05f, sy, peakX - W * 0.085f, sy - H * 0.01f);
                snow.CloseFigure();
                using (var br = new SolidBrush(C("#f7f3ee"))) g.FillPath(br, snow);
            }
            // mist bands
            for (int i = 0; i < 2; i++)
            {
                var rect = new RectangleF(0, H * (0.58f + i * 0.1f), W, H * 0.14f);
                using (var br = new LinearGradientBrush(new RectangleF(rect.X, rect.Y - 1, rect.Width, rect.Height + 2), Color.White, Color.White, 90f))
                {
                    var cb = new ColorBlend(3);
                    cb.Colors = new[] { Color.FromArgb(0, 250, 242, 235), Color.FromArgb(90, 246, 232, 220), Color.FromArgb(0, 250, 242, 235) };
                    cb.Positions = new[] { 0f, 0.5f, 1f };
                    br.InterpolationColors = cb;
                    g.FillRectangle(br, rect);
                }
            }
            // foreground hills
            Hill(g, H * 0.82f, H * 0.04f, 1.3f, C("#2b3650"), 0.3f);
            Hill(g, H * 0.9f, H * 0.035f, 2.1f, C("#1c2438"), 1.7f);
        }
        Grain(bmp, 5, 27);
    }

    static void Hill(Graphics g, float y, float amp, float freq, Color col, float phase)
    {
        var pts = new List<PointF>();
        for (float x = -20; x <= W + 20; x += 20 * S)
            pts.Add(new PointF(x, y + amp * (float)Math.Sin(x / W * Math.PI * freq + phase) + amp * 0.4f * (float)Math.Sin(x / W * Math.PI * freq * 3.1 + phase * 2)));
        pts.Add(new PointF(W + 20, H + 20)); pts.Add(new PointF(-20, H + 20));
        using (var br = new SolidBrush(col)) g.FillPolygon(br, pts.ToArray());
    }

    // Enso: an ink brush circle on washi paper, with a small red seal.
    static void Enso(Bitmap bmp)
    {
        using (var g = G(bmp)) { using (var br = new SolidBrush(C("#efe7d8"))) g.FillRectangle(br, 0, 0, W, H); }
        // paper fibres and mottling
        Pixels(bmp, (int x, int y, ref double r, ref double gg, ref double b) =>
        {
            double u = x / (double)W * 2560, v = y / (double)W * 2560;
            double m = Fbm(u / 300.0, v / 300.0, 3, 4) - 0.5;
            double fib = Fbm(u / 6.0, v / 90.0, 9, 3) - 0.5;
            double d = m * 18 + fib * 10;
            r += d; gg += d; b += d * 1.1;
        });
        using (var g = G(bmp))
        {
            float cx = W * 0.5f, cy = H * 0.47f, R = H * 0.3f;
            var rnd = new Random(11);
            double start = -100, sweep = 320;
            int steps = 900;
            for (int i = 0; i < steps; i++)
            {
                double t = i / (double)steps;
                double a = (start + sweep * t) * Math.PI / 180;
                // brush pressure: heavy start, thinning tail
                double w = (1 - Math.Pow(t, 2.2)) * 0.9 + 0.1;
                float bw = (float)(w * 70 * S * (0.9 + 0.2 * Math.Sin(t * 19)));
                float rr = R + (float)(Math.Sin(t * 7) * 6 * S);
                float x = cx + rr * (float)Math.Cos(a), y = cy + rr * (float)Math.Sin(a);
                int alpha = (int)(70 * (0.6 + 0.4 * w));
                using (var br = new SolidBrush(Color.FromArgb(alpha, 24, 22, 22)))
                    g.FillEllipse(br, x - bw / 2, y - bw / 2, bw, bw);
            }
            // dry-brush streaks
            for (int k = 0; k < 60; k++)
            {
                float off = (float)((rnd.NextDouble() - 0.5) * 60 * S);
                double a0 = start + rnd.NextDouble() * 40, a1 = a0 + 200 + rnd.NextDouble() * 110;
                using (var p = new Pen(Color.FromArgb(25 + rnd.Next(40), 20, 18, 18), (float)(1 + rnd.NextDouble() * 3) * S))
                    g.DrawArc(p, cx - R - off, cy - R - off, 2 * (R + off), 2 * (R + off), (float)a0, (float)(a1 - a0));
            }
            // seal
            float s = W * 0.028f, sx = W * 0.8f, sy = H * 0.74f;
            using (var br = new SolidBrush(C("#b8352b", 225))) g.FillRectangle(br, sx, sy, s, s * 1.25f);
            using (var p = new Pen(C("#efe7d8", 200), 3 * S))
            {
                g.DrawRectangle(p, sx + s * 0.18f, sy + s * 0.18f, s * 0.64f, s * 0.89f);
                g.DrawLine(p, sx + s * 0.5f, sy + s * 0.18f, sx + s * 0.5f, sy + s * 1.07f);
            }
        }
        Grain(bmp, 4, 28);
    }

    // ---- minimal -------------------------------------------------------------------------

    // Horizon: flat sunset bands, a half sun on the line and its reflection.
    static void Horizon(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad3(g, "#1f2a4d", "#c96a6a", "#f3b27a", 0.55f);
            float hy = H * 0.62f;
            using (var br = new SolidBrush(C("#ffd9a3"))) g.FillEllipse(br, W * 0.5f - H * 0.14f, hy - H * 0.14f, H * 0.28f, H * 0.28f);
            Glow(g, W * 0.5f, hy, H * 0.7f, Color.FromArgb(90, 255, 200, 140));
            using (var br = new LinearGradientBrush(new RectangleF(0, hy, W, H - hy + 1), C("#2b2f52"), C("#121530"), 90f)) g.FillRectangle(br, 0, hy, W, H - hy);
            var rnd = new Random(5);
            for (int i = 0; i < 22; i++)
            {
                float y = hy + 8 * S + i * i * 1.15f * S;
                float half = (float)(H * 0.14f * (1 - i / 26.0) * (0.7 + 0.5 * rnd.NextDouble()));
                using (var p = new Pen(C("#ffcf96", (int)(170 * (1 - i / 24.0))), (2 + i * 0.25f) * S))
                    g.DrawLine(p, W * 0.5f - half, y, W * 0.5f + half, y);
            }
        }
        Grain(bmp, 5, 31);
    }

    // Dunes: layered soft curves in sand and terracotta.
    static void Dunes(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad(g, "#f4dcc0", "#e9b991");
            Glow(g, W * 0.8f, H * 0.2f, H * 0.5f, Color.FromArgb(120, 255, 245, 225));
            string[] cols = { "#e2a77c", "#d48e66", "#c27552", "#a95e43", "#8a4936", "#6b372b" };
            for (int i = 0; i < cols.Length; i++)
            {
                float y = H * (0.42f + i * 0.1f);
                var pts = new List<PointF>();
                for (float x = -20; x <= W + 20; x += 16 * S)
                {
                    double u = x / W;
                    pts.Add(new PointF(x, y + (float)(H * 0.06 * Math.Sin(u * Math.PI * (1.2 + i * 0.35) + i * 1.7) + H * 0.025 * Math.Sin(u * Math.PI * 4.1 + i))));
                }
                pts.Add(new PointF(W + 20, H + 20)); pts.Add(new PointF(-20, H + 20));
                using (var br = new LinearGradientBrush(new RectangleF(0, y - H * 0.1f, W, H * 0.35f), C(cols[i]), Lerp(C(cols[i]), C("#3a1f19"), 0.25), 90f))
                    g.FillPolygon(br, pts.ToArray());
            }
        }
        Grain(bmp, 5, 32);
    }

    // Moon: a large pale moon in a deep blue sky with thin cloud lines.
    static void Moon(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad(g, "#0f1a33", "#24345c");
            float cx = W * 0.68f, cy = H * 0.38f, r = H * 0.2f;
            Glow(g, cx, cy, r * 2.6f, Color.FromArgb(80, 190, 205, 255));
            using (var br = new SolidBrush(C("#efe9da"))) g.FillEllipse(br, cx - r, cy - r, 2 * r, 2 * r);
            using (var path = new GraphicsPath())
            {
                path.AddEllipse(cx - r, cy - r, 2 * r, 2 * r);
                using (var br = new PathGradientBrush(path))
                {
                    br.CenterPoint = new PointF(cx - r * 0.3f, cy - r * 0.3f);
                    br.CenterColor = Color.FromArgb(0, 255, 255, 255);
                    br.SurroundColors = new[] { Color.FromArgb(60, 160, 150, 140) };
                    g.FillPath(br, path);
                }
            }
            var rnd = new Random(3);
        }
        Pixels(bmp, (int x, int y, ref double r, ref double g, ref double b) =>
        {
            if (y < H * 0.75 && Rand(x, y, 77) > 0.99965) { double v = 120 + 120 * Rand(x, y, 78); r = Math.Max(r, v); g = Math.Max(g, v); b = Math.Max(b, v + 10); }
        });
        Grain(bmp, 5, 33);
    }

    // Contours: topographic lines over a slate gradient.
    static void Contours(Bitmap bmp)
    {
        using (var g = G(bmp)) VGrad(g, "#1d2a33", "#111a20");
        Pixels(bmp, (int x, int y, ref double r, ref double gg, ref double b) =>
        {
            double u = x / (double)W * 2560 / 700.0, v = y / (double)W * 2560 / 700.0;
            double f = Fbm(u, v, 41, 4) * 14;
            double fx = Fbm(u + 0.002, v, 41, 4) * 14 - f, fy = Fbm(u, v + 0.002, 41, 4) * 14 - f;
            double grad = Math.Sqrt(fx * fx + fy * fy) / 0.002 * (2560.0 / W / 700.0); // change per pixel
            double frac = f - Math.Floor(f);
            double dist = Math.Min(frac, 1 - frac) / Math.Max(grad, 1e-6);
            double line = Math.Max(0, 1 - dist / (1.6 * S));
            bool major = ((int)Math.Floor(f + 0.5)) % 5 == 0;
            double k = line * (major ? 0.8 : 0.45);
            r += (150 - r) * k; gg += (205 - gg) * k; b += (200 - b) * k;
        });
        Grain(bmp, 5, 34);
    }

    // Graphite: nearly plain, a soft diagonal light on dark grey.
    static void Graphite(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            using (var br = new LinearGradientBrush(new Rectangle(0, 0, W, H), C("#3a3d42"), C("#16181b"), 35f)) g.FillRectangle(br, 0, 0, W, H);
            Glow(g, W * 0.2f, H * 0.15f, W * 0.6f, Color.FromArgb(40, 255, 255, 255));
        }
        Grain(bmp, 7, 35);
    }

    // Dots: a fine dot grid over a cool gradient, fading toward the edges.
    static void Dots(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            using (var br = new LinearGradientBrush(new Rectangle(0, 0, W, H), C("#1b2140"), C("#2c1b3d"), 20f)) g.FillRectangle(br, 0, 0, W, H);
            float step = 34 * S, rad = 2.2f * S;
            for (float y = step / 2; y < H; y += step)
                for (float x = step / 2; x < W; x += step)
                {
                    double dx = x / W - 0.5, dy = y / H - 0.5;
                    double f = Math.Max(0, 1 - Math.Sqrt(dx * dx + dy * dy) * 1.5);
                    int a = (int)(35 + 150 * f);
                    using (var br = new SolidBrush(Color.FromArgb(a, 190, 200, 255))) g.FillEllipse(br, x - rad, y - rad, 2 * rad, 2 * rad);
                }
        }
        Grain(bmp, 5, 36);
    }

    // ---- abstract ------------------------------------------------------------------------

    // Bokeh: soft out-of-focus lights.
    static void Bokeh(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad(g, "#140d1f", "#0a0f1c");
            var rnd = new Random(9);
            string[] cols = { "#ffb36b", "#ff7a8a", "#ffd56b", "#7ac8ff", "#c79bff" };
            for (int i = 0; i < 80; i++)
            {
                float x = (float)rnd.NextDouble() * W, y = (float)(H * (0.15 + 0.85 * rnd.NextDouble()));
                float r = (float)(20 + 110 * Math.Pow(rnd.NextDouble(), 2)) * S;
                Color c = C(cols[rnd.Next(cols.Length)]);
                Glow(g, x, y, r * 1.6f, Color.FromArgb(40, c));
                using (var br = new SolidBrush(Color.FromArgb(30 + rnd.Next(60), c))) g.FillEllipse(br, x - r, y - r, 2 * r, 2 * r);
                using (var p = new Pen(Color.FromArgb(50, c), 1.5f * S)) g.DrawEllipse(p, x - r, y - r, 2 * r, 2 * r);
            }
        }
        Grain(bmp, 6, 41);
    }

    // Low-poly: a jittered triangle mesh coloured from a smooth field.
    static void LowPoly(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            g.SmoothingMode = SmoothingMode.None;
            float cell = 150 * S;
            int nx = (int)(W / cell) + 3, ny = (int)(H / cell) + 3;
            var pts = new PointF[nx, ny];
            var rnd = new Random(12);
            for (int j = 0; j < ny; j++)
                for (int i = 0; i < nx; i++)
                    pts[i, j] = new PointF((i - 1) * cell + (float)(rnd.NextDouble() - 0.5) * cell * 0.7f, (j - 1) * cell + (float)(rnd.NextDouble() - 0.5) * cell * 0.7f);
            for (int j = 0; j < ny - 1; j++)
                for (int i = 0; i < nx - 1; i++)
                {
                    var a = pts[i, j]; var b = pts[i + 1, j]; var c = pts[i, j + 1]; var d = pts[i + 1, j + 1];
                    Tri(g, a, b, d, rnd); Tri(g, a, d, c, rnd);
                }
        }
        Grain(bmp, 4, 42);
    }

    static void Tri(Graphics g, PointF a, PointF b, PointF c, Random rnd)
    {
        float cx = (a.X + b.X + c.X) / 3 / W, cy = (a.Y + b.Y + c.Y) / 3 / H;
        double t = 0.55 * cx + 0.45 * cy + (rnd.NextDouble() - 0.5) * 0.08;
        Color col = Ramp(t, "#1b1b4b", "#3c2c7a", "#7a3b8f", "#c24d7c", "#f08a5d");
        double shade = 0.9 + 0.2 * rnd.NextDouble();
        col = Color.FromArgb(Math.Min(255, (int)(col.R * shade)), Math.Min(255, (int)(col.G * shade)), Math.Min(255, (int)(col.B * shade)));
        using (var br = new SolidBrush(col)) g.FillPolygon(br, new[] { a, b, c });
        using (var p = new Pen(col, 1)) g.DrawPolygon(p, new[] { a, b, c });
    }

    // Flow: thin lines following a smooth field, cyan to violet on near-black.
    static void Flow(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad(g, "#0b1020", "#070a14");
            var rnd = new Random(13);
            for (int k = 0; k < 2600; k++)
            {
                double x = rnd.NextDouble() * W, y = rnd.NextDouble() * H;
                var pts = new List<PointF>();
                for (int s = 0; s < 120; s++)
                {
                    pts.Add(new PointF((float)x, (float)y));
                    double u = x / W * 2560 / 900.0, v = y / W * 2560 / 900.0;
                    double ang = Fbm(u, v, 51, 3) * Math.PI * 4;
                    x += Math.Cos(ang) * 6 * S; y += Math.Sin(ang) * 6 * S;
                    if (x < -10 || y < -10 || x > W + 10 || y > H + 10) break;
                }
                if (pts.Count < 8) continue;
                Color col = Ramp(pts[0].X / W * 0.7 + pts[0].Y / H * 0.3, "#3ee6d2", "#4b8dff", "#a45bff", "#ff5fa2");
                using (var p = new Pen(Color.FromArgb(38, col), 1.4f * S)) g.DrawLines(p, pts.ToArray());
            }
        }
        Grain(bmp, 4, 43);
    }

    // Marble: domain-warped noise through an ink, teal and gold palette.
    static void Marble(Bitmap bmp)
    {
        Pixels(bmp, (int x, int y, ref double r, ref double g, ref double b) =>
        {
            double u = x / (double)W * 2560 / 650.0, v = y / (double)W * 2560 / 650.0;
            double qx = Fbm(u, v, 61, 4), qy = Fbm(u + 5.2, v + 1.3, 62, 4);
            double f = Fbm(u + 3.5 * qx, v + 3.5 * qy, 63, 5);
            double t = Math.Max(0, Math.Min(1, (f - 0.25) * 1.9));
            Color c = Ramp(t, "#0c1418", "#123a40", "#1f6b6b", "#d8b35c", "#f3e3b0");
            double vein = Math.Pow(Math.Abs(Math.Sin((f + qx * 0.4) * 30)), 18) * 0.25;
            r = c.R + (255 - c.R) * vein; g = c.G + (255 - c.G) * vein; b = c.B + (240 - c.B) * vein;
        });
        Grain(bmp, 4, 44);
    }

    // Prism: overlapping translucent shapes in soft colours on dark.
    static void Prism(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad(g, "#16161f", "#0e0e16");
            var shapes = new[] {
                new { c = "#ff6b8b", pts = new[] { 0.10f, 0.95f, 0.42f, 0.10f, 0.62f, 0.95f } },
                new { c = "#5ad1ff", pts = new[] { 0.35f, 0.20f, 0.90f, 0.30f, 0.60f, 0.90f } },
                new { c = "#ffd166", pts = new[] { 0.55f, 0.05f, 0.98f, 0.70f, 0.30f, 0.75f } },
                new { c = "#9b8cff", pts = new[] { 0.02f, 0.30f, 0.50f, 0.55f, 0.15f, 1.00f } },
            };
            foreach (var s in shapes)
            {
                var p = new[] { new PointF(s.pts[0] * W, s.pts[1] * H), new PointF(s.pts[2] * W, s.pts[3] * H), new PointF(s.pts[4] * W, s.pts[5] * H) };
                using (var br = new LinearGradientBrush(p[0], p[2], C(s.c, 95), C(s.c, 25))) g.FillPolygon(br, p);
                using (var pen = new Pen(C(s.c, 120), 2f * S)) g.DrawPolygon(pen, p);
            }
            Glow(g, W * 0.5f, H * 0.5f, W * 0.4f, Color.FromArgb(25, 255, 255, 255));
            Vignette(g, 120);
        }
        Grain(bmp, 5, 45);
    }

    // Borealis: green and violet curtains over a starry night.
    static void Borealis(Bitmap bmp)
    {
        using (var g = G(bmp)) VGrad(g, "#05101c", "#0c1f2e");
        Pixels(bmp, (int x, int y, ref double r, ref double gg, ref double b) =>
        {
            double u = x / (double)W, v = y / (double)H;
            double curve = 0.42 + 0.12 * Math.Sin(u * 5.2 + 0.6) + 0.05 * Math.Sin(u * 13.0 + 2.0);
            double band = Math.Exp(-Math.Pow((v - curve) / 0.09, 2));
            double rays = 0.55 + 0.45 * Fbm(u * 60, v * 1.5, 71, 3);
            double up = v < curve ? Math.Exp(-(curve - v) / 0.22) : Math.Exp(-(v - curve) / 0.05);
            double k = band * 0.6 + up * 0.5 * rays;
            k *= rays;
            double mix = Math.Max(0, Math.Min(1, (curve - v) / 0.25 + 0.3));
            double cr = 60 + 140 * mix, cg = 230 - 140 * mix, cb = 160 + 60 * mix;
            r += cr * k * 0.85; gg += cg * k * 0.85; b += cb * k * 0.85;
            if (Rand(x, y, 72) > 0.9997 && v < 0.8) { double s = 110 + 120 * Rand(x, y, 73); r = Math.Max(r, s); gg = Math.Max(gg, s); b = Math.Max(b, s); }
        });
        using (var g = G(bmp)) Hill(g, H * 0.9f, H * 0.03f, 2.3f, C("#03070d"), 0.4f);
        Grain(bmp, 4, 46);
    }

    // ---- sakura palette variants -----------------------------------------------------------

    static void Petals(Graphics g, int count, float minSize, float maxSize, int seed, float yMin, float yMax)
    {
        var rnd = new Random(seed);
        for (int i = 0; i < count; i++)
        {
            float x = (float)rnd.NextDouble() * W, y = H * (yMin + (yMax - yMin) * (float)rnd.NextDouble());
            float depth = (float)rnd.NextDouble();
            float size = (minSize + (maxSize - minSize) * depth * depth) * S;
            int alpha = (int)(80 + 150 * depth);
            Color col = Lerp(C("#f6c3d2"), C("#fde6ee"), rnd.NextDouble());
            var st = g.Save();
            g.TranslateTransform(x, y); g.RotateTransform((float)(rnd.NextDouble() * 360));
            using (var path = Petal(size))
            using (var br = new SolidBrush(Color.FromArgb(alpha, col)))
                g.FillPath(br, path);
            g.Restore(st);
        }
    }

    static void Dusk(Graphics g) { VGrad3(g, "#2a1e3f", "#7a4a74", "#e9a6b8", 0.6f); }

    // A bare branch from the top left with small blossoms, a few petals drifting.
    static void SakuraBranch(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            Dusk(g);
            Glow(g, W * 0.75f, H * 0.9f, W * 0.5f, Color.FromArgb(60, 255, 220, 200));
            var rnd = new Random(17);
            var tips = new List<PointF>();
            Branch(g, -W * 0.02f, H * 0.12f, 12, 22f * S, W * 0.2f, 0, rnd, tips);
            foreach (var t in tips)
                for (int k = 0; k < 3; k++)
                {
                    float bx = t.X + (float)(rnd.NextDouble() - 0.5) * 40 * S, by = t.Y + (float)(rnd.NextDouble() - 0.5) * 40 * S;
                    Blossom(g, bx, by, (7 + 6 * (float)rnd.NextDouble()) * S, rnd);
                }
            Petals(g, 60, 5, 11, 18, 0.3f, 1f);
        }
        Grain(bmp, 5, 51);
    }

    static void Branch(Graphics g, float x, float y, double angDeg, float width, float len, int depth, Random rnd, List<PointF> tips)
    {
        if (depth > 6 || width < 1.2f * S) { tips.Add(new PointF(x, y)); return; }
        double a = angDeg * Math.PI / 180;
        int segs = 6; float px = x, py = y;
        for (int i = 1; i <= segs; i++)
        {
            double wob = (rnd.NextDouble() - 0.5) * 0.25;
            float nx = px + (float)(Math.Cos(a + wob) * len / segs), ny = py + (float)(Math.Sin(a + wob) * len / segs);
            float w = width * (1 - 0.35f * i / segs);
            using (var p = new Pen(C("#2a1a2e", 235), w)) { p.StartCap = LineCap.Round; p.EndCap = LineCap.Round; g.DrawLine(p, px, py, nx, ny); }
            px = nx; py = ny;
        }
        if (depth >= 3 && rnd.NextDouble() < 0.5) tips.Add(new PointF(px, py));
        int kids = depth < 2 ? 2 : 2 + (rnd.NextDouble() < 0.3 ? 1 : 0);
        for (int k = 0; k < kids; k++)
        {
            double na = angDeg + (k == 0 ? -1 : 1) * (14 + rnd.NextDouble() * 26) + (k == 2 ? 30 : 0);
            Branch(g, px, py, na, width * 0.62f, len * (0.62f + 0.2f * (float)rnd.NextDouble()), depth + 1, rnd, tips);
        }
    }

    static void Blossom(Graphics g, float x, float y, float r, Random rnd)
    {
        Color col = Lerp(C("#f4b6c8"), C("#fde4ec"), rnd.NextDouble());
        double rot = rnd.NextDouble() * Math.PI;
        for (int i = 0; i < 5; i++)
        {
            double a = rot + i * Math.PI * 2 / 5;
            float px = x + (float)Math.Cos(a) * r * 0.55f, py = y + (float)Math.Sin(a) * r * 0.55f;
            using (var br = new SolidBrush(Color.FromArgb(230, col))) g.FillEllipse(br, px - r * 0.5f, py - r * 0.5f, r, r);
        }
        using (var br = new SolidBrush(C("#c2457a"))) g.FillEllipse(br, x - r * 0.18f, y - r * 0.18f, r * 0.36f, r * 0.36f);
    }

    // A pale moon over plum hills, a light scatter of petals.
    static void SakuraMoon(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad3(g, "#1f1630", "#5d3a63", "#c98aa3", 0.7f);
            float cx = W * 0.64f, cy = H * 0.36f, r = H * 0.15f;
            Glow(g, cx, cy, r * 3f, Color.FromArgb(90, 255, 214, 230));
            using (var br = new SolidBrush(C("#fbe9ef"))) g.FillEllipse(br, cx - r, cy - r, 2 * r, 2 * r);
            Hill(g, H * 0.8f, H * 0.04f, 1.4f, C("#4a2c4f"), 0.5f);
            Hill(g, H * 0.88f, H * 0.035f, 2.2f, C("#2e1b33"), 1.9f);
            Petals(g, 90, 4, 10, 19, 0f, 0.85f);
        }
        Grain(bmp, 5, 52);
    }

    // Layered hills from pale pink in the distance to deep plum in front, a soft sun.
    static void SakuraHills(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad(g, "#f6d3dc", "#e9a6b8");
            using (var br = new SolidBrush(C("#fff1f4", 230))) g.FillEllipse(br, W * 0.22f, H * 0.16f, H * 0.2f, H * 0.2f);
            Glow(g, W * 0.22f + H * 0.1f, H * 0.26f, H * 0.6f, Color.FromArgb(80, 255, 245, 248));
            string[] cols = { "#e3a2b6", "#cf8aa3", "#b06f8e", "#8c5579", "#633f60", "#3d2742" };
            for (int i = 0; i < cols.Length; i++)
            {
                float y = H * (0.4f + i * 0.1f);
                var pts = new List<PointF>();
                for (float x = -20; x <= W + 20; x += 16 * S)
                {
                    double u = x / W;
                    pts.Add(new PointF(x, y + (float)(H * 0.05 * Math.Sin(u * Math.PI * (1.1 + i * 0.4) + i * 2.1) + H * 0.02 * Math.Sin(u * Math.PI * 4.3 + i))));
                }
                pts.Add(new PointF(W + 20, H + 20)); pts.Add(new PointF(-20, H + 20));
                using (var br = new SolidBrush(C(cols[i]))) g.FillPolygon(br, pts.ToArray());
            }
            Petals(g, 70, 4, 9, 20, 0f, 1f);
        }
        Grain(bmp, 5, 53);
    }

    // Abstract: soft pink, plum and peach light with a band of fine ribbons.
    static void SakuraMist(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            VGrad(g, "#2a1e3f", "#4a2c52");
            Glow(g, W * 0.2f, H * 0.3f, W * 0.45f, Color.FromArgb(200, 233, 150, 180));
            Glow(g, W * 0.75f, H * 0.25f, W * 0.4f, Color.FromArgb(170, 150, 100, 190));
            Glow(g, W * 0.55f, H * 0.85f, W * 0.45f, Color.FromArgb(190, 250, 190, 170));
            Glow(g, W * 0.95f, H * 0.8f, W * 0.3f, Color.FromArgb(160, 210, 110, 150));
        }
        ApplyGlows(bmp);
        using (var g = G(bmp))
        {
            for (int i = 0; i < 46; i++)
            {
                float t = i / 46f;
                int alpha = (int)(14 + 60 * Math.Pow(Math.Sin(Math.PI * t), 2));
                using (var pen = new Pen(Color.FromArgb(alpha, 255, 226, 236), 2.2f * S))
                {
                    var pts = new List<PointF>();
                    for (float x = -40; x <= W + 40; x += 16 * S)
                    {
                        double u = x / W;
                        pts.Add(new PointF(x, (float)(H * (0.5 + 0.15 * Math.Sin(2.0 * u * Math.PI + 1.0 + t * 1.4) + 0.08 * Math.Sin(5.0 * u + t * 3.0) - 0.16 * t + 0.08))));
                    }
                    g.DrawCurve(pen, pts.ToArray(), 0.5f);
                }
            }
        }
        Grain(bmp, 6, 54);
    }

    // A still lake at dusk: pink sky, a pale sun on the water line, petals floating.
    static void SakuraLake(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            float hy = H * 0.6f;
            VGrad3(g, "#2a1e3f", "#8a5580", "#f0b4c4", 0.75f);
            using (var br = new SolidBrush(C("#fff0f3"))) g.FillEllipse(br, W * 0.5f - H * 0.09f, hy - H * 0.09f, H * 0.18f, H * 0.18f);
            Glow(g, W * 0.5f, hy, H * 0.6f, Color.FromArgb(90, 255, 220, 230));
            using (var br = new LinearGradientBrush(new RectangleF(0, hy, W, H - hy + 1), C("#5b3a62"), C("#24182f"), 90f)) g.FillRectangle(br, 0, hy, W, H - hy);
            var rnd = new Random(8);
            for (int i = 0; i < 20; i++)
            {
                float y = hy + 6 * S + i * i * 1.2f * S;
                float half = (float)(H * 0.09f * (1 - i / 24.0) * (0.7 + 0.5 * rnd.NextDouble()));
                using (var p = new Pen(C("#ffd9e3", (int)(170 * (1 - i / 22.0))), (2 + i * 0.25f) * S))
                    g.DrawLine(p, W * 0.5f - half, y, W * 0.5f + half, y);
            }
            // floating petals: flattened by perspective
            for (int i = 0; i < 70; i++)
            {
                float x = (float)rnd.NextDouble() * W, t = (float)rnd.NextDouble();
                float y = hy + (H - hy) * t * t;
                float sz = (4 + 10 * t) * S;
                var st = g.Save();
                g.TranslateTransform(x, y); g.ScaleTransform(1f, 0.45f); g.RotateTransform((float)(rnd.NextDouble() * 360));
                using (var path = Petal(sz)) using (var br = new SolidBrush(C("#f6c3d2", 120 + (int)(100 * t)))) g.FillPath(br, path);
                g.Restore(st);
            }
            Petals(g, 40, 4, 9, 21, 0f, 0.55f);
        }
        Grain(bmp, 5, 55);
    }

    // Wave scales in pink on plum, fading toward a pink glow at the bottom.
    static void SakuraWaves(Bitmap bmp)
    {
        using (var g = G(bmp))
        {
            float R = 96 * S;
            int rows = (int)(H / (R * 0.5f)) + 4;
            for (int j = -2; j < rows; j++)
            {
                float cy = j * R * 0.5f;
                float off = (j % 2 == 0) ? 0 : R;
                double t = Math.Max(0, Math.Min(1, cy / H));
                Color fill = Ramp(t, "#2a1e3f", "#5d3a63", "#b9708f");
                for (float cx = -2 * R + off; cx < W + 2 * R; cx += 2 * R)
                {
                    using (var br = new SolidBrush(fill)) g.FillEllipse(br, cx - R, cy - R, 2 * R, 2 * R);
                    for (int k = 0; k < 4; k++)
                    {
                        float rr = R * (1f - k * 0.22f);
                        using (var p = new Pen(Color.FromArgb(150 - k * 18, 246, 195, 210), 2.4f * S))
                            g.DrawArc(p, cx - rr, cy - rr, 2 * rr, 2 * rr, 180, 180);
                    }
                }
            }
            Glow(g, W * 0.7f, H * 1.0f, W * 0.55f, Color.FromArgb(60, 255, 210, 220));
            Petals(g, 60, 4, 9, 22, 0f, 1f);
            Vignette(g, 110);
        }
        Grain(bmp, 6, 56);
    }
}

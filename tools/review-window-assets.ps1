<#
.SYNOPSIS
  Builds the small Owner review window images from the Owner's original PNGs.

.DESCRIPTION
  The originals are not in this repository.
  This script reads them, cleans the edge haze, crops, scales them down and
  writes the embedded copies to src/owner_review/assets/. It prints the
  SHA-256 of every input and output; src/owner_review/assets/README.md lists
  the outputs. It changes nothing else. Run it with Windows PowerShell 5.1
  (powershell.exe, .NET Framework System.Drawing); pwsh 7 needs extra
  assembly references.

  Steps for each image, in order:
    1. Optional crop rectangle (source pixels).
    2. Optional clear rectangle: alpha set to 0 (used to cut a logo fragment).
    3. Alpha clean-up: alpha below Low becomes 0, alpha at or above High
       becomes 255, values between are stretched linearly. This removes the
       faint white haze around the hair and the slight see-through of the
       body (the generator left body alpha at about 250).
    4. Trim to the bounding box of the remaining opaque pixels.
    5. Scale to the target width with high-quality bicubic sampling on
       premultiplied pixels (no dark or light fringe), then save as PNG.

.EXAMPLE
  powershell.exe -NoProfile -File tools/review-window-assets.ps1 -Waiting a.png -Paused b.png -Hurry c.png
#>
param(
    [Parameter(Mandatory)] [string] $Waiting,
    [Parameter(Mandatory)] [string] $Paused,
    [Parameter(Mandatory)] [string] $Hurry,
    [string] $OutDir = (Join-Path $PSScriptRoot '..\src\owner_review\assets'),
    [int] $Width = 360,
    [int] $Low = 112,
    [int] $High = 224
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;

public static class ReviewAssets {
    public static Bitmap Clean(Bitmap source, Rectangle crop, Rectangle clear, int low, int high) {
        if (crop.IsEmpty) crop = new Rectangle(0, 0, source.Width, source.Height);
        var bmp = source.Clone(crop, PixelFormat.Format32bppArgb);
        var data = bmp.LockBits(new Rectangle(0, 0, bmp.Width, bmp.Height), ImageLockMode.ReadWrite, PixelFormat.Format32bppArgb);
        var px = new byte[data.Stride * bmp.Height];
        Marshal.Copy(data.Scan0, px, 0, px.Length);
        int minX = bmp.Width, minY = bmp.Height, maxX = -1, maxY = -1;
        for (int y = 0; y < bmp.Height; y++) {
            for (int x = 0; x < bmp.Width; x++) {
                int i = y * data.Stride + x * 4;
                int a = px[i + 3];
                if (!clear.IsEmpty && clear.Contains(x + crop.X, y + crop.Y)) a = 0;
                else if (a < low) a = 0;
                else if (a >= high) a = 255;
                else a = (a - low) * 255 / (high - low);
                px[i + 3] = (byte)a;
                if (a == 0) { px[i] = 0; px[i + 1] = 0; px[i + 2] = 0; continue; }
                if (x < minX) minX = x; if (x > maxX) maxX = x;
                if (y < minY) minY = y; if (y > maxY) maxY = y;
            }
        }
        Marshal.Copy(px, 0, data.Scan0, px.Length);
        bmp.UnlockBits(data);
        if (maxX < 0) throw new InvalidOperationException("image is empty after clean-up");
        var trimmed = bmp.Clone(new Rectangle(minX, minY, maxX - minX + 1, maxY - minY + 1), PixelFormat.Format32bppArgb);
        bmp.Dispose();
        return trimmed;
    }

    public static Bitmap Scale(Bitmap source, int width) {
        int height = (int)Math.Round((double)source.Height * width / source.Width);
        var pre = new Bitmap(source.Width, source.Height, PixelFormat.Format32bppPArgb);
        using (var g = Graphics.FromImage(pre)) { g.CompositingMode = CompositingMode.SourceCopy; g.DrawImage(source, 0, 0, source.Width, source.Height); }
        var result = new Bitmap(width, height, PixelFormat.Format32bppPArgb);
        using (var g = Graphics.FromImage(result)) {
            g.CompositingMode = CompositingMode.SourceCopy;
            g.InterpolationMode = InterpolationMode.HighQualityBicubic;
            g.PixelOffsetMode = PixelOffsetMode.HighQuality;
            g.SmoothingMode = SmoothingMode.HighQuality;
            using (var attributes = new ImageAttributes()) {
                attributes.SetWrapMode(WrapMode.TileFlipXY);
                g.DrawImage(pre, new Rectangle(0, 0, width, height), 0, 0, pre.Width, pre.Height, GraphicsUnit.Pixel, attributes);
            }
        }
        pre.Dispose();
        var straight = new Bitmap(width, height, PixelFormat.Format32bppArgb);
        using (var g = Graphics.FromImage(straight)) { g.CompositingMode = CompositingMode.SourceCopy; g.DrawImage(result, 0, 0, width, height); }
        result.Dispose();
        return straight;
    }
}
'@

$jobs = @(
    # Waiting: the serious face. The rows below 1170 hold the triangle logo
    # fragment at the lower left; cropping them keeps a straight bottom edge.
    @{ In = $Waiting; Out = 'sora-waiting.png'; Crop = [System.Drawing.Rectangle]::new(0, 0, 1199, 1170); Clear = [System.Drawing.Rectangle]::Empty },
    @{ In = $Paused;  Out = 'sora-paused.png';  Crop = [System.Drawing.Rectangle]::Empty; Clear = [System.Drawing.Rectangle]::Empty },
    @{ In = $Hurry;   Out = 'sora-hurry.png';   Crop = [System.Drawing.Rectangle]::Empty; Clear = [System.Drawing.Rectangle]::Empty }
)
New-Item -ItemType Directory -Force $OutDir | Out-Null
foreach ($job in $jobs) {
    $inHash = (Get-FileHash -LiteralPath $job.In -Algorithm SHA256).Hash
    $source = [System.Drawing.Bitmap]::FromFile((Resolve-Path -LiteralPath $job.In).Path)
    $clean = [ReviewAssets]::Clean($source, $job.Crop, $job.Clear, $Low, $High)
    $small = [ReviewAssets]::Scale($clean, $Width)
    $outPath = Join-Path $OutDir $job.Out
    $small.Save($outPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $outHash = (Get-FileHash -LiteralPath $outPath -Algorithm SHA256).Hash
    '{0}: source {1}x{2} sha256={3} -> {4}x{5} {6} bytes sha256={7}' -f $job.Out, $source.Width, $source.Height, $inHash,
        $small.Width, $small.Height, (Get-Item $outPath).Length, $outHash
    $source.Dispose(); $clean.Dispose(); $small.Dispose()
}

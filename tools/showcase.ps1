# Captures the README's showcase image, .github/readme/dock.png: the dock with Start's menu open
# on the left and the volume mixer open on the right, over the desktop wallpaper.
#
# Run it while the dock runs, with auto-hide off. It covers the primary monitor with a window
# that shows only the wallpaper, so no open window ends up in the image, and lifts the dock above
# it. Then it opens each pop-up with `--poke` (pop-ups opened that way don't take focus and close
# by themselves), captures the bottom of the screen around the dock each time, and joins the left
# half of the menu's capture to the right half of the mixer's. Nothing is clicked or typed.
#
# Check the image by eye before committing it: the dock shows your apps, tray icons and clock.

param(
    [string]$Out = (Join-Path (Split-Path $PSScriptRoot -Parent) '.github\readme\dock.png'),
    # Apps, tray icons and mixer rows to leave out of the image, by a word of their name or
    # program path (the dock's showcase mode, `win-dock --showcase`).
    [string[]]$Hide = @('tixati'),
    # The captured area at 100% scale, centred on the dock at the bottom of the screen.
    [int]$Width = 1640,
    [int]$Height = 760
)

Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices; using System.Text;
public static class Showcase {
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr v);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr FindWindowW(string c, string t);
    // In C#, so the title is a real null: PowerShell would pass $null as "" and match nothing.
    public static IntPtr Dock() { return FindWindowW("WinDock", null); }
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint f);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern bool SystemParametersInfoW(uint a, uint b, StringBuilder s, uint f);
    delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
    public static string Wallpaper() { var sb = new StringBuilder(520); SystemParametersInfoW(0x73, 520, sb, 0); return sb.ToString(); }
    // Whether one of the dock's pop-ups is on screen.
    public static bool PopupOpen() {
        bool found = false;
        EnumWindows((h, l) => {
            if (!IsWindowVisible(h)) return true;
            var c = new StringBuilder(64); GetClassNameW(h, c, 64);
            var n = c.ToString();
            if (n == "WinDockMenu" || n == "WinDockMixer" || n == "WinDockOverflow" || n == "WinDockCalendar") found = true;
            return true;
        }, IntPtr.Zero);
        return found;
    }
}
'@
# Physical pixels for the capture and the stage window.
[Showcase]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null

$dock = [Showcase]::Dock()
$proc = Get-Process win-dock -ErrorAction SilentlyContinue | Select-Object -First 1
if ($dock -eq [IntPtr]::Zero -or -not $proc) {
    Write-Output 'The dock is not running. Start it, then run this again.'
    exit 1
}
$exe = $proc.Path
$scale = [Showcase]::GetDpiForWindow($dock) / 96.0
$w = [int]($Width * $scale)
$h = [int]($Height * $scale)
$screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
$region = New-Object System.Drawing.Rectangle ([int]($screen.X + ($screen.Width - $w) / 2)), ($screen.Bottom - $h), $w, $h

# The stage: the wallpaper filling the primary monitor, as the desktop shows it.
$path = [Showcase]::Wallpaper()
$image = if ($path -and (Test-Path $path)) { [System.Drawing.Image]::FromFile($path) } else { $null }
$stage = New-Object System.Windows.Forms.Form
$stage.FormBorderStyle = 'None'
$stage.StartPosition = 'Manual'
# 1 px short of the top: a captionless window covering the whole monitor is a fullscreen app to
# the dock and to explorer, and the dock steps out of the way of those.
$stage.Bounds = New-Object System.Drawing.Rectangle $screen.X, ($screen.Y + 1), $screen.Width, ($screen.Height - 1)
$stage.ShowInTaskbar = $false
$stage.TopMost = $true
$stage.BackColor = [System.Drawing.Color]::FromArgb(16, 32, 72)
$stage.Add_Paint({
    param($s, $e)
    if ($image) {
        $k = [Math]::Max($screen.Width / $image.Width, $screen.Height / $image.Height)
        $iw = $image.Width * $k
        $ih = $image.Height * $k
        $e.Graphics.InterpolationMode = 'HighQualityBicubic'
        $e.Graphics.DrawImage($image, [single](($screen.Width - $iw) / 2), [single](($screen.Height - $ih) / 2 - 1), [single]$iw, [single]$ih)
    }
})

function Wait-Pumping([int]$ms) {
    $until = (Get-Date).AddMilliseconds($ms)
    while ((Get-Date) -lt $until) {
        [System.Windows.Forms.Application]::DoEvents()
        Start-Sleep -Milliseconds 15
    }
}

function Get-Capture([string]$what) {
    $t0 = Get-Date
    while ([Showcase]::PopupOpen() -and ((Get-Date) - $t0).TotalSeconds -lt 10) { Wait-Pumping 200 }
    & $exe --poke $what | Out-Null
    Wait-Pumping 800
    $bmp = New-Object System.Drawing.Bitmap $region.Width, $region.Height
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($region.X, $region.Y, 0, 0, $region.Size)
    $g.Dispose()
    return $bmp
}

try {
    if ($Hide.Count -gt 0) { & $exe --showcase ($Hide -join ',') | Out-Null }
    $stage.Show()
    Wait-Pumping 300
    # The stage went in above every topmost window; put the dock back above it.
    [Showcase]::SetWindowPos($dock, [IntPtr](-1), 0, 0, 0, 0, 0x13) | Out-Null
    # Long enough for the dock to close the gaps the left-out apps leave.
    Wait-Pumping 600
    $menu = Get-Capture 'menu'
    $mixer = Get-Capture 'mixer'
} finally {
    $stage.Close()
    if ($image) { $image.Dispose() }
    if ($Hide.Count -gt 0) { & $exe --showcase | Out-Null }
}

# Left half from the menu's capture, right half from the mixer's: the stage and the dock are the
# same in both, so the seam doesn't show.
$result = New-Object System.Drawing.Bitmap $region.Width, $region.Height
$g = [System.Drawing.Graphics]::FromImage($result)
$half = [int]($region.Width / 2)
$g.DrawImage($menu, (New-Object System.Drawing.Rectangle 0, 0, $half, $region.Height), (New-Object System.Drawing.Rectangle 0, 0, $half, $region.Height), 'Pixel')
$g.DrawImage($mixer, (New-Object System.Drawing.Rectangle $half, 0, ($region.Width - $half), $region.Height), (New-Object System.Drawing.Rectangle $half, 0, ($region.Width - $half), $region.Height), 'Pixel')
$g.Dispose()
New-Item -ItemType Directory -Force (Split-Path $Out -Parent) | Out-Null
$result.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$menu.Dispose(); $mixer.Dispose(); $result.Dispose()
Write-Output "Saved $Out ($($region.Width) x $($region.Height))."

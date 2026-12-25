# Installs dist/Lyra-*-setup.exe for the current user, starts Lyra on a clean profile, and takes a
# picture of the screen: once on mock data and once as a new user sees it. Then uninstalls.
# For CI: it opens windows and ends with Lyra's settings folder gone.
$ErrorActionPreference = 'Stop'
$out = New-Item -ItemType Directory -Force dist/smoke
$setup = Get-Item dist/Lyra-*-setup.exe
$app = "$env:LOCALAPPDATA\Programs\Lyra"

Add-Type -AssemblyName System.Windows.Forms, System.Drawing
function Save-Screen($name) {
    $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $image = New-Object System.Drawing.Bitmap $b.Width, $b.Height
    [System.Drawing.Graphics]::FromImage($image).CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
    $image.Save("$out\$name.png")
}

Start-Process $setup -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -Wait
Get-ChildItem $app | Format-Table Length, Name

$env:RUST_LOG = 'info'
foreach ($run in @{ name = 'mock'; args = @('--mock') }, @{ name = 'first-run'; args = @() }) {
    $p = @{ FilePath = "$app\lyra.exe"; PassThru = $true; RedirectStandardError = "$out\$($run.name).log" }
    if ($run.args) { $p.ArgumentList = $run.args }
    $lyra = Start-Process @p
    Start-Sleep 15
    Save-Screen $run.name
    Get-Content "$out\$($run.name).log"
    if ($lyra.HasExited) { throw "Lyra ended by itself with code $($lyra.ExitCode) ($($run.name))" }
    "$($run.name): running, window title '$((Get-Process -Id $lyra.Id).MainWindowTitle)', " +
        "$([int]((Get-Process -Id $lyra.Id).WorkingSet64 / 1MB)) MB"
    Stop-Process $lyra
    Wait-Process $lyra.Id -ErrorAction SilentlyContinue
}

Start-Process "$app\unins000.exe" -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES' -Wait
Start-Sleep 3
if (Test-Path "$app\lyra.exe") { throw 'the uninstaller left lyra.exe behind' }

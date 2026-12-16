<#
.SYNOPSIS
  Install the built Freefall MSI, check what a user sees, then remove it.

.DESCRIPTION
  For a throwaway Windows machine (the msi CI job), run as administrator. It
  installs the MSI silently and checks:
  - Apps and features lists Freefall (an uninstall entry named Freefall, with
    its version and the uninstall command);
  - the Start menu entry "Freefall" points at bin\freefall-app.exe, and
    "Freefall (Terminal Preview)" points at freefall.cmd;
  - the installed files are there, freefall-app.exe --smoke-test passes
    (offscreen Direct2D + WIC + CredStore), and the installed brain imports
    including freefall.audio.tts and the parts of pywin32 that mcp uses;
  - bin\ is on the machine PATH, and freefall-brain.cmd, freefall-windows.exe,
    and freefall-app.exe found by name there are the installed ones;
  - removing it takes away the entry, both Start menu entries, the folder and
    the PATH entry.
  Both msiexec logs are written next to the MSI.

.EXAMPLE
  pwsh clients/windows/packaging/check-msi.ps1 -Msi clients/windows/packaging/out/Freefall-0.2.0-x64.msi
#>
param(
  [Parameter(Mandatory = $true)] [string] $Msi,
  # Default: the version in the file name build-msi.ps1 gives it.
  [string] $Version = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$Msi = (Resolve-Path -LiteralPath $Msi).Path
if (-not $Version) {
  if ((Split-Path -Leaf $Msi) -notmatch '^Freefall-(\d+\.\d+\.\d+)-x64\.msi$') { throw "pass -Version: no version in the file name $Msi" }
  $Version = $Matches[1]
}
$Logs = Split-Path -Parent $Msi
$InstallDir = Join-Path $env:ProgramFiles "Freefall"
$Shortcut = Join-Path $env:ProgramData "Microsoft\Windows\Start Menu\Programs\Freefall.lnk"
$TerminalShortcut = Join-Path $env:ProgramData "Microsoft\Windows\Start Menu\Programs\Freefall (Terminal Preview).lnk"
$UninstallKeys = @(
  "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*",
  "HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*"
)

function Get-AppsEntry {
  @(Get-ItemProperty -Path $UninstallKeys -ErrorAction SilentlyContinue |
    Where-Object { $_.PSObject.Properties["DisplayName"] -and $_.DisplayName -ceq "Freefall" })
}

function Invoke-Msiexec([string[]] $Arguments) {
  $p = Start-Process -FilePath "msiexec.exe" -ArgumentList $Arguments -Wait -PassThru
  # 3010: done, a restart is needed to finish; 1641: done, a restart was started.
  if ($p.ExitCode -notin @(0, 3010, 1641)) { throw "msiexec $($Arguments -join ' ') exited with $($p.ExitCode)" }
}

if (Get-AppsEntry) { throw "Freefall is already installed on this machine; this check needs a clean one" }

Write-Host "install"
Invoke-Msiexec @("/i", "`"$Msi`"", "/qn", "/norestart", "/l*v", "`"$(Join-Path $Logs 'install.log')`"")

$Entry = @(Get-AppsEntry)
if ($Entry.Count -ne 1) { throw "Apps and features: expected one Freefall entry, found $($Entry.Count)" }
$Entry = $Entry[0]
if ($Entry.DisplayVersion -ne $Version) { throw "Apps and features: version $($Entry.DisplayVersion), expected $Version" }
if ($Entry.Publisher -ne "Freefall") { throw "Apps and features: publisher '$($Entry.Publisher)'" }
if (-not ($Entry.UninstallString -match "MsiExec\.exe")) { throw "Apps and features: no uninstall command ($($Entry.UninstallString))" }
$HasDisplayIcon = ($Entry.PSObject.Properties["DisplayIcon"] -and $Entry.DisplayIcon)
$HasProductIcon = @(Get-ChildItem "HKLM:\SOFTWARE\Classes\Installer\Products" -ErrorAction SilentlyContinue |
  ForEach-Object { Get-ItemProperty $_.PSPath -ErrorAction SilentlyContinue } |
  Where-Object { $_.ProductName -ceq "Freefall" -and $_.ProductIcon }).Count -gt 0
if (-not ($HasDisplayIcon -or $HasProductIcon)) { throw "Apps and features: missing DisplayIcon / ProductIcon" }
Write-Host "Apps and features: $($Entry.DisplayName) $($Entry.DisplayVersion)"

foreach ($f in @("freefall.cmd", "freefall-brain.cmd", "bin\freefall-brain.cmd", "bin\freefall-windows.exe", "bin\freefall-app.exe", "brain\python\python.exe", "LICENSE.txt")) {
  if (-not (Test-Path -LiteralPath (Join-Path $InstallDir $f))) { throw "missing after install: $f" }
}

# What a user types in a new CMD window finds all commands on PATH (public
# #1105: freefall-brain.cmd was only in the install folder, not on PATH). A new
# terminal reads PATH from the registry; this process still has the old one.
# The installer adds bin\ to the machine PATH (System="yes"), and the
# uninstall takes it away again (public #1131).
function Get-MachinePathEntries {
  @(([Environment]::GetEnvironmentVariable("Path", "Machine") + "") -split ";" |
    Where-Object { $_ } | ForEach-Object { $_.TrimEnd("\") })
}
$BinDir = Join-Path $InstallDir "bin"
if ((Get-MachinePathEntries) -notcontains $BinDir) { throw "machine PATH is missing $BinDir" }
# cmd.exe and where.exe look in the current folder before PATH: run from one
# with no launcher in it, so only the installed copy can answer (public #1131).
Push-Location -LiteralPath $env:TEMP
$OldPath = $env:Path
$env:Path = [Environment]::GetEnvironmentVariable("Path", "Machine") + ";" + [Environment]::GetEnvironmentVariable("Path", "User")
try {
  foreach ($Name in @("freefall-brain.cmd", "freefall-windows.exe", "freefall-app.exe")) {
    $Found = @(& where.exe $Name 2>$null)
    if ($LASTEXITCODE -ne 0 -or -not $Found) { throw "$Name is not on PATH after install" }
    $Want = Join-Path $BinDir $Name
    if ($Found[0].Trim() -ne $Want) { throw "$Name resolves to '$($Found[0])', expected '$Want'" }
    Write-Host "on PATH: $Name -> $($Found[0])"
  }
  # By name, through the bin\ launcher, to the brain: it answers --help.
  $Help = & cmd.exe /d /c "freefall-brain.cmd --help" | Out-String
  if ($LASTEXITCODE -ne 0 -or $Help -notmatch "usage") { throw "freefall-brain.cmd --help by name failed: $Help" }
  Write-Host "freefall-brain.cmd by name: starts the brain"

  # Smoke-test the native GUI binary (offscreen Direct2D + WIC + CredStore).
  # Use Start-Process -Wait because freefall-app.exe uses the Windows GUI subsystem.
  $AppExe = Join-Path $BinDir "freefall-app.exe"
  $Smoke = Start-Process -FilePath $AppExe -ArgumentList @("--smoke-test") -Wait -PassThru
  if ($Smoke.ExitCode -ne 0) { throw "freefall-app.exe --smoke-test exited with $($Smoke.ExitCode)" }
  Write-Host "freefall-app.exe --smoke-test: ok"
} finally {
  $env:Path = $OldPath
  Pop-Location
}
# The launchers keep CRLF line ends (cmd can miss a goto label in LF-only files).
$Launcher = [IO.File]::ReadAllText((Join-Path $InstallDir "freefall.cmd"))
if ($Launcher -match "[^\r]`n") { throw "freefall.cmd was installed with LF-only line ends" }

$Shell = New-Object -ComObject WScript.Shell
if (-not (Test-Path -LiteralPath $Shortcut)) { throw "no Start menu entry at $Shortcut" }
$Link = $Shell.CreateShortcut($Shortcut)
$Want = Join-Path $BinDir "freefall-app.exe"
if ($Link.TargetPath -ne $Want) { throw "the Start menu entry points at '$($Link.TargetPath)', expected '$Want'" }
if ($Link.IconLocation -notmatch "FreefallIcon\.ico") { throw "the Start menu entry icon is '$($Link.IconLocation)', expected FreefallIcon.ico" }
Write-Host "Start menu: Freefall -> $($Link.TargetPath)"

if (-not (Test-Path -LiteralPath $TerminalShortcut)) { throw "no Terminal Preview Start menu entry at $TerminalShortcut" }
$TerminalLink = $Shell.CreateShortcut($TerminalShortcut)
$WantTerminal = Join-Path $InstallDir "freefall.cmd"
if ($TerminalLink.TargetPath -ne $WantTerminal) { throw "the Terminal Preview Start menu entry points at '$($TerminalLink.TargetPath)', expected '$WantTerminal'" }
if ($TerminalLink.IconLocation -notmatch "FreefallIcon\.ico") { throw "the Terminal Preview Start menu entry icon is '$($TerminalLink.IconLocation)', expected FreefallIcon.ico" }
Write-Host "Start menu: Freefall (Terminal Preview) -> $($TerminalLink.TargetPath)"

$Python = Join-Path $InstallDir "brain\python\python.exe"
& $Python -I -B -c "import freefall.cli, freefall.audio.tts, pywintypes, win32api, win32con, win32job, mcp.os.win32.utilities; print('installed brain imports')"
if ($LASTEXITCODE -ne 0) { throw "the installed brain does not import" }

Write-Host "uninstall"
Invoke-Msiexec @("/x", "`"$Msi`"", "/qn", "/norestart", "/l*v", "`"$(Join-Path $Logs 'uninstall.log')`"")
if (Get-AppsEntry) { throw "Apps and features still lists Freefall after uninstall" }
if (Test-Path -LiteralPath $Shortcut) { throw "the Start menu entry is still there after uninstall" }
if (Test-Path -LiteralPath $TerminalShortcut) { throw "the Terminal Preview Start menu entry is still there after uninstall" }
if (Test-Path -LiteralPath $InstallDir) { throw "$InstallDir is still there after uninstall" }
if ((Get-MachinePathEntries) -contains $BinDir) { throw "machine PATH still has $BinDir after uninstall" }
Write-Host "install check: PASS"

<#
.SYNOPSIS
Install, upgrade and remove the Scryer Transcode MSI on a disposable machine.

.DESCRIPTION
Run it elevated on a CI runner that has no Scryer Transcode installed; it
refuses to start where one is. It checks:

- a silent install refuses any STARTMODE but user or service, and refuses
  service in a build that does not offer it;
- the installed files are the staged ones, with the shortcut, the recorded
  start mode and the MSI recorded as the owner of the installation;
- an upgrade keeps the recorded start mode, a mode on the command line wins
  over it, and a build without service mode falls back to user;
- another build of the installed version replaces every program file, the tray
  with its unchanged file version among them, and leaves one installation;
- an uninstall removes the programs, the shortcut and both recorded values,
  and leaves files it did not install and the user's folders alone; it asks the
  tray to take back its start at sign-in, an upgrade does not, and a missing
  tray does not fail it.

MsiPath is the MSI to test. The two older versions it upgrades from, and a
second build of the newer of them, are built here from StageDir, with service
mode offered.
#>
[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)]
  [string]$MsiPath,

  [Parameter(Mandatory = $true)]
  [string]$StageDir,

  [Parameter(Mandatory = $true)]
  [string]$WorkDir
)

$ErrorActionPreference = "Stop"
$stage = (Resolve-Path -LiteralPath $StageDir).ProviderPath.TrimEnd('\')
$release = (Resolve-Path -LiteralPath $MsiPath).ProviderPath
$installed = Join-Path $env:ProgramFiles "Scryer Transcode"
$shortcut = Join-Path ([Environment]::GetFolderPath("CommonPrograms")) "Scryer Transcode.lnk"
$key = "HKLM:\Software\Scryer Media\Scryer Transcode"
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null
$work = (Resolve-Path -LiteralPath $WorkDir).ProviderPath
$success = 0
$installFailure = 1603

function Invoke-Msi([string]$Label, [string[]]$Arguments) {
  $log = Join-Path $work "$Label.log"
  $process = Start-Process "$env:SystemRoot\System32\msiexec.exe" -PassThru `
    -ArgumentList ($Arguments + @("/qn", "/norestart", "/l*v", "`"$log`""))
  # Reading the handle now keeps the exit code readable after the wait.
  $null = $process.Handle
  if (-not $process.WaitForExit(600000)) { throw "$Label did not finish; see $log" }
  $process.ExitCode
}

function Assert-ExitCode([string]$Label, [int]$Expected, [string[]]$Arguments) {
  $code = Invoke-Msi $Label $Arguments
  if ($code -ne $Expected) {
    Get-Content -LiteralPath (Join-Path $work "$Label.log") -Tail 80
    throw "$Label exited with $code, not $Expected."
  }
  Write-Host "$Label exited with $code as expected"
}

# Whether the uninstall asked the tray to take back its start at sign-in.
function Assert-CleanupRan([string]$Label, [bool]$Expected) {
  $ran = [bool](Select-String -LiteralPath (Join-Path $work "$Label.log") -SimpleMatch -Quiet "Doing action: ForgetSignInStart")
  if ($ran -ne $Expected) { throw "${Label}: the tray's uninstall cleanup ran: $ran, expected: $Expected." }
}

function Assert-StartMode([string]$Expected) {
  $value = (Get-ItemProperty -LiteralPath $key).StartMode
  if ($value -cne $Expected) { throw "The recorded start mode is '$value', not '$Expected'." }
}

# The tray's updater reads this value, as a string, in the 64-bit registry.
function Assert-Owner {
  $view = [Microsoft.Win32.RegistryKey]::OpenBaseKey("LocalMachine", "Registry64")
  $opened = $view.OpenSubKey("Software\Scryer Media\Scryer Transcode")
  if (-not $opened) { throw "The installation's registry key is missing." }
  try {
    $owner = $opened.GetValue("DistributionOwner")
    if ($owner -cne "msi") { throw "The recorded owner is '$owner', not 'msi'." }
    $kind = $opened.GetValueKind("DistributionOwner")
    if ($kind -ne "String") { throw "The recorded owner is a $kind value, not a String." }
  }
  finally {
    $opened.Dispose()
    $view.Dispose()
  }
}

function Assert-Installed([string]$From = $stage) {
  $files = @(Get-ChildItem -LiteralPath $From -Recurse -File -Force)
  foreach ($file in $files) {
    $copy = Join-Path $installed $file.FullName.Substring($From.Length + 1)
    if ((Get-FileHash -LiteralPath $copy).Hash -ne (Get-FileHash -LiteralPath $file.FullName).Hash) {
      throw "$copy is not the staged file."
    }
  }
  $count = @(Get-ChildItem -LiteralPath $installed -Recurse -File -Force).Count
  if ($count -ne $files.Count) { throw "$count files are installed, $($files.Count) were staged." }
  if (-not (Test-Path -LiteralPath $shortcut)) { throw "The start-menu shortcut is missing." }
  Assert-Owner
}

function Assert-NotInstalled {
  if ((Test-Path -LiteralPath $installed) -or (Test-Path -LiteralPath $shortcut) -or (Test-Path -LiteralPath $key)) {
    throw "A refused install left something behind."
  }
}

if ((Test-Path -LiteralPath $installed) -or (Test-Path -LiteralPath $key)) {
  throw "Scryer Transcode is already on this machine; this test needs one without it."
}

$older = Join-Path $work "older.msi"
$newer = Join-Path $work "newer.msi"
& "$PSScriptRoot\build-msi.ps1" -StageDir $stage -Version "0.0.1" -OutputPath $older -ServiceModeAvailable
& "$PSScriptRoot\build-msi.ps1" -StageDir $stage -Version "0.0.2" -OutputPath $newer -ServiceModeAvailable

# Another build of the newer version: its tray has the same file version and
# other bytes.
$rebuilt = Join-Path $work "rebuilt.msi"
$rebuiltStage = Join-Path $work "rebuilt-stage"
Copy-Item -LiteralPath $stage -Destination $rebuiltStage -Recurse -Force
$rebuiltTray = Join-Path $rebuiltStage "scryer-transcode-tray.exe"
$trayVersion = (Get-Item -LiteralPath $rebuiltTray).VersionInfo.FileVersionRaw
$tray = [System.IO.File]::Open($rebuiltTray, [System.IO.FileMode]::Append)
try { $tray.Write([byte[]](1, 2, 3, 4), 0, 4) } finally { $tray.Dispose() }
if (-not $trayVersion -or (Get-Item -LiteralPath $rebuiltTray).VersionInfo.FileVersionRaw -ne $trayVersion) {
  throw "The rebuilt tray does not carry the staged tray's file version."
}
& "$PSScriptRoot\build-msi.ps1" -StageDir $rebuiltStage -Version "0.0.2" -OutputPath $rebuilt -ServiceModeAvailable

# Refusals.
Assert-ExitCode "refuse-unknown-mode" $installFailure @("/i", "`"$release`"", "STARTMODE=both")
Assert-NotInstalled
Assert-ExitCode "refuse-other-case" $installFailure @("/i", "`"$release`"", "STARTMODE=User")
Assert-NotInstalled
Assert-ExitCode "refuse-service-mode" $installFailure @("/i", "`"$release`"", "STARTMODE=service")
Assert-NotInstalled

# The default, and an upgrade that keeps what was chosen.
Assert-ExitCode "install-service" $success @("/i", "`"$older`"", "STARTMODE=service")
Assert-StartMode "service"
Assert-ExitCode "upgrade-keeps-service" $success @("/i", "`"$newer`"")
Assert-CleanupRan "upgrade-keeps-service" $false
Assert-StartMode "service"
Assert-ExitCode "upgrade-without-service-mode" $success @("/i", "`"$release`"")
Assert-StartMode "user"
Assert-Installed
Assert-ExitCode "refuse-downgrade" $installFailure @("/i", "`"$newer`"")
Assert-Installed

# An uninstall, with files beside the installed ones that are not its own.
$neighbour = Join-Path $installed "ffmpeg\kept.txt"
Set-Content -LiteralPath $neighbour -Value "keep"
$settings = Join-Path $env:LOCALAPPDATA "ScryerMedia\ScryerTranscode\packaging-test.txt"
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $settings) | Out-Null
Set-Content -LiteralPath $settings -Value "keep"
Assert-ExitCode "uninstall" $success @("/x", "`"$release`"")
Assert-CleanupRan "uninstall" $true
foreach ($file in $neighbour, $settings) {
  if ((Get-Content -LiteralPath $file -Raw).Trim() -ne "keep") { throw "The uninstall changed $file." }
  Remove-Item -LiteralPath $file
}
if (@(Get-ChildItem -LiteralPath $installed -Recurse -File -Force).Count -ne 0) { throw "The uninstall left installed files." }
if ((Test-Path -LiteralPath $shortcut) -or (Test-Path -LiteralPath $key)) {
  throw "The uninstall left the shortcut or the recorded values."
}
Get-ChildItem -LiteralPath $installed -Recurse -Directory -Force |
  Sort-Object { $_.FullName.Length } -Descending | ForEach-Object { Remove-Item -LiteralPath $_.FullName }
Remove-Item -LiteralPath $installed

# A first install without a mode, and an explicit one over an earlier choice.
Assert-ExitCode "install-service-again" $success @("/i", "`"$older`"", "STARTMODE=service")
Assert-ExitCode "upgrade-to-user" $success @("/i", "`"$newer`"", "STARTMODE=user")
Assert-StartMode "user"
Assert-Installed

# Another build of the same version takes the installed one's place.
Assert-ExitCode "replace-same-version" $success @("/i", "`"$rebuilt`"")
Assert-CleanupRan "replace-same-version" $false
Assert-StartMode "user"
Assert-Installed $rebuiltStage
Assert-ExitCode "uninstall-rebuilt" $success @("/x", "`"$rebuilt`"")
Assert-NotInstalled
Assert-ExitCode "install-default" $success @("/i", "`"$release`"")
Assert-StartMode "user"
Assert-Installed
# The tray cannot be started for its cleanup here; the uninstall still works.
Remove-Item -LiteralPath (Join-Path $installed "scryer-transcode-tray.exe")
Assert-ExitCode "uninstall-release" $success @("/x", "`"$release`"")
Assert-NotInstalled
Write-Host "Install, upgrade, refusal and uninstall checks passed"

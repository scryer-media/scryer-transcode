<#
.SYNOPSIS
Build the Scryer Transcode MSI (x64) from a staged folder.

.DESCRIPTION
StageDir is the folder packaging/stage.sh writes for x86_64-pc-windows-msvc.
It must hold exactly what packaging/files.json lists. The finished MSI's file
table is compared with the folder, so a file that was staged and not packed
stops the build.

Needs the WiX 4.0.5 command line tool and its UI extension:

  dotnet tool install --global wix --version 4.0.5
  wix extension add --global WixToolset.UI.wixext/4.0.5

Nothing is signed unless CertificateThumbprint names a certificate in the
current user's store: then the staged programs are signed in place, and the
MSI after it is built, with SignTool.
#>
[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)]
  [string]$StageDir,

  [Parameter(Mandatory = $true)]
  [string]$Version,

  [Parameter(Mandatory = $true)]
  [string]$OutputPath,

  # Offers "Run as a system service". Off until the worker can be a service.
  [switch]$ServiceModeAvailable,

  [string]$CertificateThumbprint,

  [string]$SignToolPath = "signtool.exe",

  [string]$TimestampUrl = "http://timestamp.acs.microsoft.com"
)

$ErrorActionPreference = "Stop"

if ($Version -notmatch '^(\d+)\.(\d+)\.(\d+)$' -or
    [long]$Matches[1] -gt 255 -or [long]$Matches[2] -gt 255 -or [long]$Matches[3] -gt 65535) {
  throw "An MSI version is major.minor.patch, at most 255.255.65535; got '$Version'."
}

function Get-StagedFile([string]$Root) {
  Get-ChildItem -LiteralPath $Root -Recurse -File -Force | ForEach-Object {
    [pscustomobject]@{
      Name = $_.FullName.Substring($Root.Length + 1).Replace('\', '/')
      Path = $_.FullName
      Length = $_.Length
    }
  }
}

function Invoke-Sign([string[]]$Path) {
  & $SignToolPath sign /sha1 $CertificateThumbprint /fd SHA256 /tr $TimestampUrl /td SHA256 $Path
  if ($LASTEXITCODE -ne 0) { throw "SignTool failed with exit code $LASTEXITCODE." }
}

# The staged folder, against the list.
$stage = (Resolve-Path -LiteralPath $StageDir).ProviderPath.TrimEnd('\')
$list = Get-Content -LiteralPath (Join-Path $PSScriptRoot "..\files.json") -Raw | ConvertFrom-Json
$programs = @($list.programs | ForEach-Object { "$_.exe" })
$wanted = $programs + @($list.texts)
$staged = @(Get-StagedFile $stage)
foreach ($name in $wanted) {
  $file = $staged | Where-Object { $_.Name -ceq $name }
  if (-not $file) { throw "The staged folder has no $name." }
  if ($file.Length -eq 0) { throw "$name is empty in the staged folder." }
}
$folderTexts = @($staged | Where-Object {
  $name = $_.Name
  @($list.text_folders | Where-Object { $name.StartsWith("$_/", [StringComparison]::Ordinal) }).Count -gt 0
})
foreach ($folder in $list.text_folders) {
  if (-not ($folderTexts | Where-Object { $_.Name.StartsWith("$folder/", [StringComparison]::Ordinal) })) {
    throw "The staged folder has nothing in $folder."
  }
}
$unlisted = @($staged | Where-Object { $_.Name -cnotin $wanted -and $_.Name -cnotin $folderTexts.Name })
if ($unlisted.Count -gt 0) { throw "Not in files.json: $($unlisted.Name -join ', ')" }

if ($CertificateThumbprint) {
  Invoke-Sign ($staged | Where-Object { $_.Name -cin $programs } | ForEach-Object Path)
  $staged = @(Get-StagedFile $stage)
}

$wix = Get-Command wix.exe, wix -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $wix) { throw "The WiX command line tool is not on PATH." }

$output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputPath)
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $output) | Out-Null
$work = Join-Path ([IO.Path]::GetTempPath()) ("scryer-transcode-msi-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $work | Out-Null
try {
  # texts.wxs: a component for each licence, note and key file, in the staged
  # layout.
  # Identifiers come from the path, so they are the same in every version.
  $sha = [Security.Cryptography.SHA256]::Create()
  function Get-Id([string]$Prefix, [string]$Name) {
    $hash = $sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($Name))
    $Prefix + [BitConverter]::ToString($hash, 0, 12).Replace("-", "")
  }
  $folders = @{ "" = "INSTALLFOLDER"; "ffmpeg" = "FFMPEGFOLDER" }
  $directories = [Text.StringBuilder]::new()
  $components = [Text.StringBuilder]::new()
  function Get-FolderId([string]$Folder) {
    if (-not $folders.ContainsKey($Folder)) {
      $cut = $Folder.LastIndexOf("/")
      $parent = if ($cut -lt 0) { "" } else { $Folder.Substring(0, $cut) }
      $parentId = Get-FolderId $parent
      $id = Get-Id "D" $Folder
      $leaf = [Security.SecurityElement]::Escape($Folder.Substring($cut + 1))
      [void]$directories.AppendLine("    <DirectoryRef Id=""$parentId""><Directory Id=""$id"" Name=""$leaf"" /></DirectoryRef>")
      $folders[$Folder] = $id
    }
    $folders[$Folder]
  }
  foreach ($text in $staged | Where-Object { $_.Name -cnotin $programs } | Sort-Object Name) {
    $cut = $text.Name.LastIndexOf("/")
    $folderId = Get-FolderId $(if ($cut -lt 0) { "" } else { $text.Name.Substring(0, $cut) })
    $source = [Security.SecurityElement]::Escape($text.Path)
    [void]$components.AppendLine("      <Component Id=""$(Get-Id "C" $text.Name)"" Directory=""$folderId"" Bitness=""always64"">")
    [void]$components.AppendLine("        <File Id=""$(Get-Id "F" $text.Name)"" Source=""$source"" KeyPath=""yes"" />")
    [void]$components.AppendLine("      </Component>")
  }
  $texts = Join-Path $work "texts.wxs"
  [IO.File]::WriteAllText($texts, @"
<Wix xmlns="http://wixtoolset.org/schemas/v4/wxs">
  <Fragment>
$directories    <ComponentGroup Id="Texts">
$components    </ComponentGroup>
  </Fragment>
</Wix>
"@)

  $serviceMode = if ($ServiceModeAvailable) { "1" } else { "0" }
  & $wix.Source build -arch x64 -ext WixToolset.UI.wixext `
    -d "StageDir=$stage" -d "ProductVersion=$Version" -d "SERVICEMODE_AVAILABLE=$serviceMode" `
    -intermediatefolder (Join-Path $work "obj") -pdbtype none -o $output `
    (Join-Path $PSScriptRoot "scryer-transcode.wxs") $texts
  if ($LASTEXITCODE -ne 0) { throw "WiX failed with exit code $LASTEXITCODE." }

  # Every staged file, and nothing else, is in the MSI. The database is opened
  # read-only and let go before the file is signed.
  $installer = New-Object -ComObject WindowsInstaller.Installer
  $database = $installer.OpenDatabase($output, 0)
  $view = $database.OpenView('SELECT `FileName`, `FileSize` FROM `File`')
  [void]$view.Execute()
  $packed = @(while ($record = $view.Fetch()) {
    "$($record.StringData(1).Split('|')[-1]) $($record.IntegerData(2))"
  })
  [void]$view.Close()
  foreach ($object in $view, $database, $installer) {
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($object)
  }
  [GC]::Collect()
  [GC]::WaitForPendingFinalizers()
  $expected = @($staged | ForEach-Object { "$($_.Name.Split('/')[-1]) $($_.Length)" })
  $differences = @(Compare-Object -CaseSensitive ($expected | Sort-Object) ($packed | Sort-Object))
  if ($differences.Count -gt 0) {
    throw "The MSI and the staged folder differ: $(($differences | ForEach-Object { "$($_.SideIndicator) $($_.InputObject)" }) -join '; ')"
  }
  if ($CertificateThumbprint) { Invoke-Sign $output }
} finally {
  # Only the folder this script made, under a name nothing else has.
  Remove-Item -LiteralPath $work -Recurse -Force
}
Write-Host "Built $output with $($staged.Count) files; service mode $(if ($ServiceModeAvailable) { 'offered' } else { 'not offered' })."

<#
.SYNOPSIS
Check that files carry Scryer Media LLC's timestamped Authenticode signature.
#>
[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)]
  [string[]]$Path
)

$ErrorActionPreference = "Stop"
$kits = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin"
$tool = Get-ChildItem -Path "$kits\*\x64\signtool.exe" -File |
  Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
if (-not $tool) { throw "The Windows SDK's SignTool was not found." }

foreach ($item in $Path) {
  $file = (Get-Item -LiteralPath $item).FullName
  $name = Split-Path -Leaf $file
  # The certificate report stays out of the log. Warnings fail too.
  & $tool.FullName verify /pa /all /tw $file *> $null
  if ($LASTEXITCODE -ne 0) { throw "$name failed SignTool's trust or timestamp check." }
  $signature = Get-AuthenticodeSignature -LiteralPath $file
  if ($signature.Status -ne "Valid" -or -not $signature.TimeStamperCertificate) {
    throw "$name has no valid, timestamped signature."
  }
  $fields = @{}
  foreach ($part in $signature.SignerCertificate.SubjectName.EnumerateRelativeDistinguishedNames()) {
    if ($part.HasMultipleElements) { throw "$name has an unexpected certificate subject." }
    $oid = $part.GetSingleElementType().Value
    # Common name, organization, locality, state and country only.
    if ($oid -notin "2.5.4.3", "2.5.4.10", "2.5.4.7", "2.5.4.8", "2.5.4.6" -or $fields.ContainsKey($oid)) {
      throw "$name has an unexpected certificate subject."
    }
    $fields[$oid] = $part.GetSingleElementValue()
  }
  if ($fields["2.5.4.3"] -cne "Scryer Media LLC" -or $fields["2.5.4.10"] -cne "Scryer Media LLC") {
    throw "$name was signed by another publisher."
  }
  Write-Host "$name carries a timestamped Scryer Media LLC signature"
}

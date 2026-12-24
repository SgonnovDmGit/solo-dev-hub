<#
.SYNOPSIS
  Owner release: check runners, merge dev, send the same tag to GitHub then Gitea.
.DESCRIPTION
  Run from dev after pushing to both remotes. -Check only reads runner status.
.EXAMPLE
  & ".\scripts\release.ps1" -Version 1.19.0 -Description "Linux and rules"
#>
[CmdletBinding(DefaultParameterSetName = 'Release')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Release')][ValidatePattern('^\d+\.\d+\.\d+$')][string]$Version,
    [Parameter(Mandatory, ParameterSetName = 'Release')][string]$Description,
    [Parameter(Mandatory, ParameterSetName = 'Check')][switch]$Check
)

$ErrorActionPreference = "Stop"
Push-Location (Split-Path $PSScriptRoot -Parent)
try {
    if ($Check) {
        node scripts/release.mjs --check
    } else {
        node scripts/release.mjs $Version $Description
    }
    if ($LASTEXITCODE -ne 0) { throw "Release step failed (exit $LASTEXITCODE)" }
} finally {
    Pop-Location
}

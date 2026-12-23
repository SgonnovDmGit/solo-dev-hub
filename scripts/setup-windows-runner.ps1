<#
Check the Windows host by default. -Install registers a repository-only runner
and starts it under the current interactive user at logon, without elevation.
#>
[CmdletBinding()]
param([switch]$Install)

$ErrorActionPreference = 'Stop'
$taskName = 'SoloDevHub-Gitea'
$dir = Join-Path $env:LOCALAPPDATA 'Programs\SoloDevHubRunner'
$exe = Join-Path $dir 'gitea-runner.exe'
$config = Join-Path $dir 'config.yaml'
$identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
$version = '6.2.1'
$checksum = '2a733d13c892166fc1e339d6f23ef68ba09bc47dddc65795d53e1ff96ffba15e'

Push-Location (Split-Path $PSScriptRoot -Parent)
try {
    foreach ($cmd in 'node.exe','npm.cmd','git.exe','cargo.exe','rustc.exe','Register-ScheduledTask') {
        Get-Command $cmd | Out-Null
    }
    node -e "if(process.arch !== 'x64' || Number(process.versions.node.split('.')[0]) < 22) process.exit(1)"
    if ($LASTEXITCODE) { throw 'Expected x64 Node 22 or newer' }
    if ((rustc -vV) -notcontains 'host: x86_64-pc-windows-msvc') { throw 'Expected x64 MSVC Rust' }
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (& $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath)) {
        throw 'Install Visual Studio C++ Build Tools and the Windows SDK'
    }
    $task = Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
    if ($task -and ($task.Actions.Execute -ne $exe -or $task.Actions.WorkingDirectory -ne $dir)) {
        throw 'Unexpected existing task; refusing to replace it'
    }
    node scripts/register-windows-runner.mjs
    if ($LASTEXITCODE) { throw 'Gitea preflight failed' }
    Write-Host 'Windows prerequisites OK.'
    if (-not $Install) { return }

    if (-not (Test-Path -LiteralPath $dir)) {
        New-Item -Type Directory -Path $dir | Out-Null
        $acl = Get-Acl -LiteralPath $dir
        $acl.SetAccessRuleProtection($true, $false)
        $acl.SetAccessRule([System.Security.AccessControl.FileSystemAccessRule]::new(
            $identity.User, 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow'))
        Set-Acl -LiteralPath $dir -AclObject $acl
    }
    if (-not (Get-Acl -LiteralPath $dir).AreAccessRulesProtected) { throw 'Expected a private runner directory' }
    if (-not (Test-Path -LiteralPath $exe)) {
        $download = Join-Path $dir "runner-$version.download"
        & curl.exe -fsSL --proto '=https' --proto-redir '=https' --retry 3 `
            "https://gitea.com/gitea/runner/releases/download/v$version/gitea-runner-$version-windows-amd64.exe" -o $download
        if ($LASTEXITCODE -or (Get-FileHash $download -Algorithm SHA256).Hash -ne $checksum) {
            throw 'Runner download or checksum failed'
        }
        Move-Item -LiteralPath $download -Destination $exe
    }
    if ((Get-FileHash $exe -Algorithm SHA256).Hash -ne $checksum) { throw 'Unexpected runner binary' }
    if (-not (Test-Path -LiteralPath $config)) {
        $settings = @{
            runner = @{ file = '.runner'; capacity = 1; env_file = ''; node_download = $false; labels = @('sdh-windows:host') }
            host = @{ workdir_parent = (Join-Path $dir 'jobs') }
            cache = @{ enabled = $true; v2 = $true; dir = (Join-Path $dir 'cache') }
        }
        [IO.File]::WriteAllText($config, ($settings | ConvertTo-Json -Depth 5))
    }
    & $exe -c $config config get runner.capacity | Out-Null
    if ($LASTEXITCODE) { throw 'Invalid runner configuration' }
    node scripts/register-windows-runner.mjs --install
    if ($LASTEXITCODE) { throw 'Registration failed' }

    if (-not $task) {
        $action = New-ScheduledTaskAction -Execute $exe -Argument '-c config.yaml daemon' -WorkingDirectory $dir
        $trigger = New-ScheduledTaskTrigger -AtLogOn -User $identity.Name
        $principal = New-ScheduledTaskPrincipal -UserId $identity.Name -LogonType Interactive -RunLevel Limited
        $options = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew `
            -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)
        Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $trigger -Principal $principal -Settings $options | Out-Null
    }
    if ($task.State -ne 'Running') { Start-ScheduledTask -TaskName $taskName }
    Write-Host 'Started SoloDevHub-Gitea. Verify with node scripts/release.mjs --check-pair.'
} finally {
    Pop-Location
}

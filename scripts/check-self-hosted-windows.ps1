# Local, read-only toolchain inventory. Never run this on a public Actions
# runner until its setup-job identity is known to be safe to publish.
param([switch]$Full)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$script:missing = 0

function Check([string]$Name, [scriptblock]$Probe) {
    $ok = $false
    try { $ok = [bool](& $Probe) } catch { $ok = $false }
    if ($ok) {
        Write-Output "OK: $Name"
    } else {
        Write-Output "MISSING OR UNAVAILABLE: $Name"
        $script:missing++
    }
}

function Tool([string]$Name) {
    Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
}

Check 'Git' { $null -ne (Tool 'git.exe') }
Check 'Rust stable x64 MSVC toolchain and target' {
    $rustup = Tool 'rustup.exe'
    if ($null -eq $rustup) { return $false }
    $toolchain = 'stable-x86_64-pc-windows-msvc'
    # Inventory first: do not invoke a rustup proxy that could install a toolchain.
    $installed = @(& $rustup.Source toolchain list 2>$null)
    if ($LASTEXITCODE -ne 0 -or -not ($installed -match "^$toolchain(?:\s|$)")) {
        return $false
    }
    $targets = @(& $rustup.Source target list --installed --toolchain $toolchain 2>$null)
    if ($LASTEXITCODE -ne 0 -or $targets -notcontains 'x86_64-pc-windows-msvc') {
        return $false
    }
    $null = & $rustup.Source run $toolchain cargo --version 2>$null
    return ($LASTEXITCODE -eq 0)
}
Check '.NET 10 SDK' {
    $dotnet = Tool 'dotnet.exe'
    if ($null -eq $dotnet) { return $false }
    $sdks = @(& $dotnet.Source --list-sdks 2>$null)
    return ($LASTEXITCODE -eq 0 -and [bool]($sdks -match '^10\.0\.'))
}
Check 'Visual C++ x64 compiler and linker' {
    $vswhere = Tool 'vswhere.exe'
    $locator = if ($null -ne $vswhere) { $vswhere.Source } else {
        Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    }
    if (-not (Test-Path -LiteralPath $locator -PathType Leaf)) { return $false }
    $instances = @(& $locator -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null)
    if ($LASTEXITCODE -ne 0) { return $false }
    foreach ($instance in $instances) {
        $toolsDir = Join-Path $instance 'VC\Tools\MSVC'
        foreach ($version in @(Get-ChildItem -LiteralPath $toolsDir -Directory -ErrorAction SilentlyContinue)) {
            $bin = Join-Path $version.FullName 'bin\Hostx64\x64'
            if ((Test-Path -LiteralPath (Join-Path $bin 'cl.exe') -PathType Leaf) -and
                (Test-Path -LiteralPath (Join-Path $bin 'link.exe') -PathType Leaf)) {
                return $true
            }
        }
    }
    return $false
}
Check 'Windows SDK (headers and x64 libraries)' {
    $roots = @(
        'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots',
        'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows Kits\Installed Roots'
    )
    foreach ($key in $roots) {
        $root = (Get-ItemProperty -LiteralPath $key -ErrorAction SilentlyContinue).KitsRoot10
        if (-not $root) { continue }
        foreach ($sdk in @(Get-ChildItem -LiteralPath (Join-Path $root 'Include') -Directory -ErrorAction SilentlyContinue)) {
            if ((Test-Path -LiteralPath (Join-Path $sdk.FullName 'um\Windows.h') -PathType Leaf) -and
                (Test-Path -LiteralPath (Join-Path $root "Lib\$($sdk.Name)\um\x64\kernel32.lib") -PathType Leaf)) {
                return $true
            }
        }
    }
    return $false
}

if ($Full) {
    Check 'Node.js 20 or newer' {
        $node = Tool 'node.exe'
        if ($null -eq $node) { return $false }
        $version = & $node.Source --version 2>$null
        if ($LASTEXITCODE -ne 0 -or "$version" -notmatch '^v(\d+)\.') { return $false }
        return ([int]$Matches[1] -ge 20)
    }
    Check 'npm' { $null -ne (Tool 'npm.cmd') }
}

if ($script:missing -gt 0) {
    Write-Output 'Preflight incomplete. No installations attempted.'
    exit 1
}
Write-Output 'Preflight passed. No installations attempted. Build and tests not executed.'
exit 0

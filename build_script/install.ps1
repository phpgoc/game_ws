param([string]$BuildProfile)
$ErrorActionPreference = 'Stop'

if (!$BuildProfile -or $BuildProfile -in @('-h', '--help')) {
    Write-Output 'Usage: .\build_script\install.ps1 <server|windows|android|all>'
    Write-Output 'Installs Python 3.11+, Rust and build tools. Android SDK licenses require confirmation.'
    exit 0
}
if ($BuildProfile -notin @('server', 'windows', 'android', 'all') -or $args.Count) {
    throw 'Expected one profile: server, windows, android or all.'
}
if ($env:OS -ne 'Windows_NT') { throw 'Use install.sh on Linux/macOS.' }
if (!(Get-Command winget -ErrorAction SilentlyContinue)) { throw 'Install Microsoft App Installer (winget), then retry.' }

function Invoke-Checked([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -notin @(0, 3010)) { throw "$Program exited with code $LASTEXITCODE" }
}
function Install-Package([string]$Id, [string[]]$Extra = @()) {
    & winget list --exact --id $Id --accept-source-agreements --disable-interactivity | Out-Null
    if ($LASTEXITCODE -ne 0) {
        Invoke-Checked 'winget' (@('install', '--exact', '--id', $Id, '--accept-package-agreements', '--accept-source-agreements', '--disable-interactivity') + $Extra)
    }
}

$python = $null
foreach ($candidate in @('python', 'python3', 'py')) {
    if (Get-Command $candidate -ErrorAction SilentlyContinue) {
        $result = & $candidate -c 'import sys; print(sys.executable); sys.exit(sys.version_info < (3, 11))' 2>$null
        if ($LASTEXITCODE -eq 0) { $python = ($result | Select-Object -Last 1).Trim(); break }
    }
}
if (!$python) {
    Install-Package 'Python.Python.3.13'
    foreach ($path in @("$env:LOCALAPPDATA\Programs\Python\Python313\python.exe", "$env:ProgramFiles\Python313\python.exe")) {
        if (Test-Path -LiteralPath $path) { $python = $path; break }
    }
    if (!$python) { throw 'Python installed. Reopen PowerShell and run this installer again.' }
}
if (!(Test-Path -LiteralPath "$env:USERPROFILE/.cargo/bin/rustup.exe")) {
    Install-Package 'Rustlang.Rustup'
}
# Rust Android JNI 也要在 Windows 上运行 build scripts，因此各 profile 均需要 MSVC。
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
$cpp = $null
if (Test-Path -LiteralPath $vswhere) {
    $cpp = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
}
if (!$cpp) {
    Install-Package 'Microsoft.VisualStudio.2022.BuildTools' @('--override', '--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended')
}
if (!(Test-Path -LiteralPath $vswhere)) { throw 'Visual Studio Installer is missing; finish installing C++ Build Tools and retry.' }
$cpp = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$cpp) { throw 'Install the Desktop development with C++ workload and Windows SDK in Visual Studio Installer, then retry.' }
if ($BuildProfile -in @('android', 'all')) { Install-Package 'EclipseAdoptium.Temurin.17.JDK' }
$env:PATH = "$env:USERPROFILE\.cargo\bin;$([Environment]::GetEnvironmentVariable('Path', 'Machine'));$([Environment]::GetEnvironmentVariable('Path', 'User'));$env:PATH"
if ($BuildProfile -in @('android', 'all')) {
    $jdk = Get-ChildItem -LiteralPath "$env:ProgramFiles\Eclipse Adoptium" -Directory -Filter 'jdk-17*' -ErrorAction SilentlyContinue |
        Sort-Object Name -Descending | Select-Object -First 1
    if ($jdk) { $env:JAVA_HOME = $jdk.FullName; $env:PATH = "$env:JAVA_HOME\bin;$env:PATH" }
}
Invoke-Checked $python @("$PSScriptRoot\build.py", 'deps', $BuildProfile)

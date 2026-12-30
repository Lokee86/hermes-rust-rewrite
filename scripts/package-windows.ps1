param(
    [string]$Destination = "",
    [string]$StagingDirectory = ""
)
$ErrorActionPreference = "Stop"
$stage = $null
$temporaryRoot = $null
Push-Location (Join-Path $PSScriptRoot "..")
try {
    if (!$Destination) { $Destination = Join-Path $PWD "dist" }
    # An explicit staging directory is retained for package inspection.
    $temporaryRoot = if (!$StagingDirectory) {
        Get-Item -LiteralPath ([System.IO.Path]::GetTempPath())
    }
    $stagePath = if ($temporaryRoot) {
        Join-Path $temporaryRoot.FullName ([guid]::NewGuid().ToString())
    } else {
        $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($StagingDirectory)
    }
    $stage = (New-Item -ItemType Directory -Path $stagePath).FullName
    $root = Join-Path $stage "Mercury"
    $null = New-Item -ItemType Directory -Path "$root/Notices" -Force
    $null = New-Item -ItemType Directory -Path $Destination -Force
    # mercury-python-host embeds this exact CPython; it ships in python\ with its DLLs beside the host.
    if (!$env:PYO3_PYTHON) { $env:PYO3_PYTHON = & (Join-Path $PSScriptRoot "python-runtime.ps1") }
    cargo build --locked --release -p mercury-cliproxyapi-launcher --features "embedded-herdr,openai-server" --bin mercury-cliproxyapi-desktop
    if ($LASTEXITCODE -ne 0) { throw "Cargo build failed ($LASTEXITCODE)" }
    cargo build --locked --release -p mercury-python-host
    if ($LASTEXITCODE -ne 0) { throw "Cargo build failed ($LASTEXITCODE)" }
    $meta = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw "Cargo metadata failed" }
    Copy-Item "$($meta.target_directory)/release/mercury-cliproxyapi-desktop.exe" "$root/Mercury.exe"
    $fixture = & (Join-Path $PSScriptRoot "prepare-herdr.ps1")
    $fixtureDir = Split-Path -Parent $fixture
    Copy-Item (Join-Path $fixtureDir "conpty") $root -Recurse
    Copy-Item (Join-Path $fixtureDir "THIRD-PARTY-NOTICES") "$root/Notices/Herdr-THIRD-PARTY-NOTICES" -Recurse
    Copy-Item (Join-Path $fixtureDir "LICENSE") "$root/Notices/Herdr-LICENSE"
    Copy-Item "$($meta.target_directory)/release/mercury-python-host.exe" $root
    $prefix = & $env:PYO3_PYTHON -c "import sys; print(sys.base_prefix)"
    # Everything plugins can use; not tests, IDLE, Tk, headers, import libraries or the interpreter executables.
    robocopy $prefix (Join-Path $root "python") /E /NFL /NDL /NJH /NJS /NP /XD (Join-Path $prefix "Lib/test") (Join-Path $prefix "Lib/idlelib") (Join-Path $prefix "Lib/tkinter") (Join-Path $prefix "Lib/turtledemo") (Join-Path $prefix "tcl") (Join-Path $prefix "include") (Join-Path $prefix "libs") (Join-Path $prefix "Scripts") /XF python.exe pythonw.exe _tkinter.pyd tcl*.dll tk*.dll
    if ($LASTEXITCODE -ge 8) { throw "Could not copy the Python runtime ($LASTEXITCODE)" }
    $global:LASTEXITCODE = 0
    # The loader finds python3XX.dll and the VC runtime next to the executable.
    Get-ChildItem $prefix -File | Where-Object { $_.Name -match '^(python3\d*|vcruntime140(_1)?)\.dll$' } | Copy-Item -Destination $root
    & $env:PYO3_PYTHON "scripts/deduplicate-windows-python.py" $root --verify-runtime
    if ($LASTEXITCODE -ne 0) { throw "Bundled Python DLL inventory or runtime probe failed ($LASTEXITCODE)" }
    $reported = & (Join-Path $root "mercury-python-host.exe") --version
    if ($LASTEXITCODE -ne 0 -or $reported -notmatch '\\Mercury\\python$') { throw "mercury-python-host does not run the bundled Python: $reported" }
    Copy-Item "assets/icon.ico" "$root/Mercury.ico"
    & $env:PYO3_PYTHON "scripts/reliquary-notices.py" stage "$root/Notices" "$root/Mercury.exe"
    if ($LASTEXITCODE -ne 0) { throw "Could not stage locked upstream licenses ($LASTEXITCODE)" }
    & $env:PYO3_PYTHON "scripts/stage-whatsapp-bridge.py" "$root/whatsapp-bridge"
    if ($LASTEXITCODE -ne 0) { throw "Could not stage the WhatsApp bridge ($LASTEXITCODE)" }
    Get-ChildItem "crates/desktop/assets/fonts" -File | Where-Object { $_.Name -match '(NOTICE|LICENSE).*\.txt$' } | Copy-Item -Destination "$root/Notices"
    & $env:PYO3_PYTHON "scripts/smoke-openai-server.py" "$root/Mercury.exe"
    if ($LASTEXITCODE -ne 0) { throw "The packaged OpenAI adapter check failed ($LASTEXITCODE)" }
    # Authenticode, when a certificate is given (a .pfx path and its password).
    if ($env:WINDOWS_CERTIFICATE) {
        $signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" | Sort-Object FullName | Select-Object -Last 1
        if (!$signtool) { throw "signtool is not installed" }
        function Sign($file) {
            & $signtool.FullName sign /f $env:WINDOWS_CERTIFICATE /p $env:WINDOWS_CERTIFICATE_PASSWORD /fd SHA256 /tr http://timestamp.digicert.com /td SHA256 $file
            if ($LASTEXITCODE -ne 0) { throw "Could not sign $file" }
        }
        Sign "$root/Mercury.exe"; Sign "$root/mercury-python-host.exe"
    }
    $iscc = @(
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
    ) | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
    if (!$iscc) {
        $iscc = Get-Command ISCC.exe -CommandType Application -ErrorAction SilentlyContinue |
            Select-Object -First 1 -ExpandProperty Path
    }
    if ($iscc) {
        $version = ($meta.packages | Where-Object { $_.name -eq "mercury-desktop" }).version
        & $iscc /Qp "/DSourceDir=$root" "/DOutputDir=$((Resolve-Path $Destination).Path)" "/DAppVersion=$version" packaging/windows/mercury.iss
        if ($LASTEXITCODE -ne 0) { throw "Could not build the installer ($LASTEXITCODE)" }
        if ($env:WINDOWS_CERTIFICATE) { Sign (Join-Path $Destination "Mercury-windows-AMD64-setup.exe") }
        Copy-Item "$Destination/Mercury-windows-AMD64-setup.exe" "$Destination/Hermes-windows-AMD64-setup.exe" -Force
    } else { Write-Warning "Inno Setup 6 is not installed; no installer was built" }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = Join-Path $stage "Mercury.zip"
    [System.IO.Compression.ZipFile]::CreateFromDirectory(
        $root, $archive, [System.IO.Compression.CompressionLevel]::Optimal, $true)
    Copy-Item -LiteralPath $archive -Destination (Join-Path $Destination "Mercury-windows-$env:PROCESSOR_ARCHITECTURE.zip") -Force
    # Preserve the launch path older scripted installers expect in the ZIP.
    $legacy = Join-Path $stage "Hermes"
    Copy-Item -LiteralPath $root -Destination $legacy -Recurse
    Rename-Item -LiteralPath "$legacy/Mercury.exe" -NewName "Hermes.exe"
    $legacyZip = Join-Path $stage "Hermes.zip"
    [System.IO.Compression.ZipFile]::CreateFromDirectory(
        $legacy, $legacyZip, [System.IO.Compression.CompressionLevel]::Optimal, $true)
    Copy-Item -LiteralPath $legacyZip -Destination "$Destination/Hermes-windows-$env:PROCESSOR_ARCHITECTURE.zip" -Force
} finally {
    try {
        if ($temporaryRoot -and $stage -and (Test-Path -LiteralPath $stage)) {
            $ownedStage = Get-Item -LiteralPath $stage -Force
            if ($ownedStage.PSIsContainer -and
                $ownedStage.Parent.FullName.TrimEnd([char]'\') -eq $temporaryRoot.FullName.TrimEnd([char]'\') -and
                !$ownedStage.Attributes.HasFlag([System.IO.FileAttributes]::ReparsePoint)) {
                Remove-Item -LiteralPath $ownedStage.FullName -Recurse -Force
            } else {
                Write-Warning "Skipping cleanup of unexpected staging path: $stage"
            }
        }
    } finally {
        Pop-Location
    }
}

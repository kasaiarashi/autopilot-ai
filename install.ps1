# Installs autopilot for the current user. No administrator rights are needed.
#
#   irm https://github.com/kasaiarashi/autopilot-ai/releases/latest/download/install.ps1 | iex
#
# Options (environment variables):
#   AUTOPILOT_VERSION        a release tag such as v0.1.0 (default: the latest)
#   AUTOPILOT_INSTALL_DIR    default: %LOCALAPPDATA%\Programs\autopilot\bin
#   AUTOPILOT_NO_PATH        set to 1 to leave your PATH alone
#   AUTOPILOT_NO_INTEGRATE   set to 1 to install no skill into agent CLIs
#   AUTOPILOT_DOWNLOAD_BASE  another place that holds the release files

# The script block keeps variables out of the caller's session. It never calls `exit`,
# which would close the terminal of someone who runs `irm ... | iex`.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'kasaiarashi/autopilot-ai'
    $processor = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    $cpu = switch ($processor) {
        'AMD64' { 'x86_64' }
        'ARM64' { 'aarch64' }
        default { throw "autopilot install: unsupported processor $processor" }
    }
    $archive = "autopilot-$cpu-pc-windows-msvc.zip"
    $version = if ($env:AUTOPILOT_VERSION) { $env:AUTOPILOT_VERSION } else { 'latest' }
    $base = if ($env:AUTOPILOT_DOWNLOAD_BASE) { $env:AUTOPILOT_DOWNLOAD_BASE }
        elseif ($version -eq 'latest') { "https://github.com/$repo/releases/latest/download" }
        else { "https://github.com/$repo/releases/download/$version" }
    $installDir = if ($env:AUTOPILOT_INSTALL_DIR) { $env:AUTOPILOT_INSTALL_DIR }
        else { Join-Path $env:LOCALAPPDATA 'Programs\autopilot\bin' }

    $work = Join-Path ([IO.Path]::GetTempPath()) ('autopilot-install-' + [guid]::NewGuid())
    New-Item -ItemType Directory -Path $work | Out-Null
    try {
        Write-Host "Downloading $archive ($version)..."
        foreach ($name in $archive, 'SHA256SUMS') {
            Invoke-WebRequest -UseBasicParsing -Uri "$base/$name" -OutFile (Join-Path $work $name)
        }
        $entry = Get-Content (Join-Path $work 'SHA256SUMS') |
            Where-Object { ($_ -split '\s+')[1] -in $archive, "*$archive" } |
            Select-Object -First 1
        if (-not $entry) { throw "autopilot install: SHA256SUMS has no entry for $archive" }
        $expected = ($entry -split '\s+')[0]
        $actual = (Get-FileHash -Algorithm SHA256 (Join-Path $work $archive)).Hash
        if ($actual -ne $expected) { throw "autopilot install: the checksum of $archive does not match; nothing was installed" }

        $unpacked = Join-Path $work 'unpacked'
        Expand-Archive -Path (Join-Path $work $archive) -DestinationPath $unpacked
        New-Item -ItemType Directory -Force -Path $installDir | Out-Null
        $program = Join-Path $installDir 'autopilot.exe'
        if (Test-Path $program) {
            # Windows cannot overwrite a running program, but it can rename it.
            Get-ChildItem $installDir -Filter 'autopilot.old*' | ForEach-Object {
                try { Remove-Item $_.FullName -Force -ErrorAction Stop } catch {}
            }
            Move-Item $program (Join-Path $installDir ('autopilot.old-' + [guid]::NewGuid())) -Force
        }
        Copy-Item (Join-Path $unpacked 'autopilot.exe') $program
    }
    finally {
        Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
    }
    Write-Host "Installed $(& $program --version) in $installDir"

    if ($env:AUTOPILOT_NO_PATH -ne '1') {
        # The registry is read without expansion, so that entries such as %USERPROFILE% stay as they are.
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        try {
            $current = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
            if (($current -split ';') -notcontains $installDir) {
                $updated = (@($current.TrimEnd(';'), $installDir) | Where-Object { $_ }) -join ';'
                $key.SetValue('Path', $updated, 'ExpandString')
                # Setting and removing a dummy variable tells Windows that the environment changed.
                $dummy = 'autopilot-install-' + [guid]::NewGuid()
                [Environment]::SetEnvironmentVariable($dummy, '1', 'User')
                [Environment]::SetEnvironmentVariable($dummy, $null, 'User')
                Write-Host "Added $installDir to your PATH. Open a new terminal to use it."
            }
        }
        finally { $key.Close() }
        if (($env:Path -split ';') -notcontains $installDir) { $env:Path = "$env:Path;$installDir" }
    }

    if ($env:AUTOPILOT_NO_INTEGRATE -ne '1') {
        & $program integrate --detected
        if ($LASTEXITCODE -ne 0) { Write-Warning 'Some skills were not installed; run: autopilot integrate' }
    }
    Write-Host 'Next: autopilot doctor'
}

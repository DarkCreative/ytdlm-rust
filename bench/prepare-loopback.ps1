param(
    [string]$RunDir = (Join-Path $PSScriptRoot '..\target\local-transport-bench'),
    [string]$Toolchain
)
$ErrorActionPreference = 'Stop'
$project = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$workspace = [IO.Path]::GetFullPath((Join-Path $RunDir 'source'))
if (Test-Path -LiteralPath $workspace) { throw "Choose a new output directory; already exists: $workspace" }
$sdk = Join-Path $workspace 'sdks\rust'
$cli = Join-Path $workspace 'crates\ytdlm-cli'
New-Item -ItemType Directory -Path $sdk,$cli | Out-Null
Copy-Item -LiteralPath "$project\Cargo.toml","$project\Cargo.lock" -Destination $workspace
Copy-Item -LiteralPath "$project\sdks\rust\Cargo.toml" -Destination $sdk
Copy-Item -LiteralPath "$project\sdks\rust\src" -Destination (Join-Path $sdk 'src') -Recurse
Copy-Item -LiteralPath "$project\crates\ytdlm-cli\Cargo.toml" -Destination $cli
Copy-Item -LiteralPath "$project\crates\ytdlm-cli\src" -Destination (Join-Path $cli 'src') -Recurse
Copy-Item -LiteralPath "$PSScriptRoot\loopback.rs" -Destination "$sdk\src\sabr\loopback_bench.rs"
# Isolated copy only: add cfg(test) benchmark module; never overwrite project source.
Add-Content -LiteralPath "$sdk\src\sabr\session.rs" -Value "`n#[cfg(test)]`n#[path = `"loopback_bench.rs`"]`nmod loopback_bench;"
Copy-Item -LiteralPath "$PSScriptRoot\init-latency.rs" -Destination "$sdk\src\sabr\init_latency_bench.rs"
Add-Content -LiteralPath "$sdk\src\sabr\session.rs" -Value "`n#[cfg(test)]`n#[path = `"init_latency_bench.rs`"]`nmod init_latency_bench;"
Copy-Item -LiteralPath "$PSScriptRoot\buffer-spool.rs" -Destination "$sdk\src\sabr\buffer_spool_bench.rs"
Add-Content -LiteralPath "$sdk\src\sabr\download.rs" -Value "`n#[cfg(test)]`n#[path = `"buffer_spool_bench.rs`"]`nmod buffer_spool_bench;"
$env:CARGO_TARGET_DIR = [IO.Path]::GetFullPath((Join-Path $RunDir 'build'))
$tool = @()
if ($Toolchain) { $tool += "+$Toolchain" }
$log = Join-Path $RunDir 'build.jsonl'
& cargo @tool test --manifest-path "$workspace\Cargo.toml" -p ytdlm-rs --lib --release --offline --locked --all-features --no-run --message-format=json > $log
if ($LASTEXITCODE) { throw 'Benchmark build failed' }
$bin = Get-Content -LiteralPath $log | ForEach-Object {
    $line = $_ | ConvertFrom-Json
    if ($line.executable -and $line.target.name -eq 'ytdlm_rs' -and $line.profile.test) { $line.executable }
} | Select-Object -Last 1
if (-not $bin) { throw 'Benchmark test binary not found' }
Set-Content -LiteralPath (Join-Path $RunDir 'benchmark-binary.txt') -Value $bin
Write-Output $bin


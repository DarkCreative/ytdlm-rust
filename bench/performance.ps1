param(
    [ValidateSet('Both', 'JavaScript')]
    [string]$Mode = 'Both',
    [string]$Target = 'aqz-KE-bpKQ',
    [ValidatePattern('^(0[.,]\d+|[1-3](?:[.,]\d+)?|4(?:[.,]0+)?)$')]
    [string]$Speed = '1.0',
    [int]$Iterations = 5,
    [int]$DownloadIterations = 2,
    [int]$GatewayIterations = 3,
    [int]$StreamSeconds = 5,
    [ValidateRange(1, 6)]
    [int]$SabrPipelineDepth = 6,
    [string]$RustBinary = (Join-Path $PSScriptRoot '..\target\release\ytdlm.exe'),
    [string]$OutputPath
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Net.Http
$repoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$javascriptEntry = Join-Path $repoRoot 'bin\ytdlm.js'
$nodeCommand = (Get-Command node.exe -ErrorAction Stop).Source
$RustBinary = [IO.Path]::GetFullPath($RustBinary)

if (-not (Test-Path -LiteralPath $javascriptEntry -PathType Leaf)) {
    throw "JavaScript CLI not found: $javascriptEntry"
}
if ($Mode -eq 'Both' -and -not (Test-Path -LiteralPath $RustBinary -PathType Leaf)) {
    throw "Rust release CLI not found: $RustBinary. Build it with cargo build --release -p ytdlm-cli, then rerun."
}
if ($Iterations -lt 1 -or $DownloadIterations -lt 1 -or $GatewayIterations -lt 1 -or $StreamSeconds -lt 1) {
    throw 'Iterations, DownloadIterations, GatewayIterations, and StreamSeconds must be positive.'
}

$variants = @('JavaScript')
if ($Mode -eq 'Both') {
    $variants += 'Rust'
}

function ConvertTo-WindowsArgument([string]$value) {
    if ($value.Length -gt 0 -and $value -notmatch '[\s"]') {
        return $value
    }
    $builder = [Text.StringBuilder]::new()
    [void]$builder.Append('"')
    $slashes = 0
    foreach ($character in $value.ToCharArray()) {
        if ($character -eq '\') {
            $slashes++
        } elseif ($character -eq '"') {
            [void]$builder.Append(('\' * (2 * $slashes + 1)))
            [void]$builder.Append('"')
            $slashes = 0
        } else {
            [void]$builder.Append(('\' * $slashes))
            [void]$builder.Append($character)
            $slashes = 0
        }
    }
    [void]$builder.Append(('\' * (2 * $slashes)))
    [void]$builder.Append('"')
    return $builder.ToString()
}

function Get-CommandSpec([string]$variant, [string[]]$arguments) {
    if ($variant -eq 'JavaScript') {
        return [pscustomobject]@{
            FileName = $nodeCommand
            Arguments = @($javascriptEntry) + $arguments
        }
    }
    return [pscustomobject]@{
        FileName = $RustBinary
        Arguments = $arguments
    }
}

function Get-Median($values) {
    $ordered = @($values | Where-Object { $null -ne $_ } | Sort-Object)
    if ($ordered.Count -eq 0) { return $null }
    $middle = [int][Math]::Floor($ordered.Count / 2)
    if ($ordered.Count % 2 -eq 1) { return [double]$ordered[$middle] }
    return [Math]::Round((([double]$ordered[$middle - 1] + [double]$ordered[$middle]) / 2), 2)
}

function Compare-Metric($javascriptValue, $rustValue) {
    if ($null -eq $javascriptValue -or $null -eq $rustValue) { return $null }
    $javascriptNumber = [double]$javascriptValue
    $rustNumber = [double]$rustValue
    [pscustomobject]@{
        javascript = $javascriptNumber
        rust = $rustNumber
        rust_minus_javascript = [Math]::Round($rustNumber - $javascriptNumber, 2)
        rust_over_javascript = if ($javascriptNumber -ne 0) {
            [Math]::Round($rustNumber / $javascriptNumber, 3)
        } else { $null }
        percent_change = if ($javascriptNumber -ne 0) {
            [Math]::Round((($rustNumber - $javascriptNumber) / $javascriptNumber) * 100, 2)
        } else { $null }
    }
}

function Invoke-ProcessCase(
    [string]$variant,
    [string]$scenario,
    [string[]]$arguments,
    [int]$timeoutSeconds,
    [int]$streamWindowMs = 0,
    [string]$outputFile
) {
    $spec = Get-CommandSpec $variant $arguments
    $startInfo = [Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $spec.FileName
    $startInfo.Arguments = (($spec.Arguments | ForEach-Object { ConvertTo-WindowsArgument ([string]$_) }) -join ' ')
    $startInfo.WorkingDirectory = $repoRoot
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    if ($variant -eq 'Rust') {
        $startInfo.EnvironmentVariables['YTDLM_SABR_PIPELINE_DEPTH'] = [string]$SabrPipelineDepth
        $rustCacheRoot = Join-Path $tempDirectory 'rust-player-cache'
        [void][IO.Directory]::CreateDirectory($rustCacheRoot)
        $startInfo.EnvironmentVariables['YTDLM_CACHE_DIR'] = $rustCacheRoot
    }

    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    $stdoutText = ''
    $stderrText = ''
    $firstByteMs = $null
    $firstClusterMs = $null
    $firstClusterByteOffset = $null
    $bytesRead = 0L
    $peakWorkingSet = 0L
    $cpuAtExitMs = 0.0
    $terminatedAtWindow = $false
    $timer = [Diagnostics.Stopwatch]::new()
    $readBuffer = [byte[]]::new(65536)
    $carry = [byte[]]::new(0)

    [void]$process.Start()
    $timer.Start()
    $stderrTask = $process.StandardError.ReadToEndAsync()

    if ($scenario -eq 'stream') {
        $readTask = $process.StandardOutput.BaseStream.ReadAsync($readBuffer, 0, $readBuffer.Length)
        while ($true) {
            if ($readTask.IsCompleted) {
                try {
                    $count = $readTask.GetAwaiter().GetResult()
                } catch {
                    $count = 0
                }
                if ($count -le 0) {
                    break
                }
                $elapsedMs = [Math]::Round($timer.Elapsed.TotalMilliseconds, 2)
                if ($null -eq $firstByteMs) {
                    $firstByteMs = $elapsedMs
                }
                $bytesBeforeRead = $bytesRead
                $bytesRead += $count

                if ($null -eq $firstClusterMs) {
                    $combined = [byte[]]::new($carry.Length + $count)
                    if ($carry.Length -gt 0) {
                        [Buffer]::BlockCopy($carry, 0, $combined, 0, $carry.Length)
                    }
                    [Buffer]::BlockCopy($readBuffer, 0, $combined, $carry.Length, $count)
                    for ($index = 0; $index -le $combined.Length - 4; $index++) {
                        if ($combined[$index] -eq 0x1f -and $combined[$index + 1] -eq 0x43 -and
                            $combined[$index + 2] -eq 0xb6 -and $combined[$index + 3] -eq 0x75) {
                            $firstClusterMs = $elapsedMs
                            $firstClusterByteOffset = [Math]::Max(0, $bytesBeforeRead - $carry.Length + $index)
                            break
                        }
                    }
                    $carryLength = [Math]::Min(3, $combined.Length)
                    $carry = [byte[]]::new($carryLength)
                    if ($carryLength -gt 0) {
                        [Buffer]::BlockCopy($combined, $combined.Length - $carryLength, $carry, 0, $carryLength)
                    }
                }
                $readTask = $process.StandardOutput.BaseStream.ReadAsync($readBuffer, 0, $readBuffer.Length)
            }

            try {
                $process.Refresh()
                $peakWorkingSet = [Math]::Max($peakWorkingSet, $process.PeakWorkingSet64)
                $cpuAtExitMs = $process.TotalProcessorTime.TotalMilliseconds
            } catch { }

            if ($timer.ElapsedMilliseconds -ge $streamWindowMs) {
                if (-not $process.HasExited) {
                    $terminatedAtWindow = $true
                    $process.Kill()
                }
                break
            }
            if ($timer.Elapsed.TotalSeconds -ge $timeoutSeconds) {
                if (-not $process.HasExited) { $process.Kill() }
                throw "$variant stream timed out after $timeoutSeconds seconds. $stderrText"
            }
            # Wake as soon as bytes arrive. Sleeping after every read throttles
            # the child process through its stdout pipe.
            if (-not $readTask.IsCompleted) {
                [void]$readTask.Wait(20)
            }
        }
    } else {
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        while (-not $process.HasExited) {
            try {
                $process.Refresh()
                $peakWorkingSet = [Math]::Max($peakWorkingSet, $process.PeakWorkingSet64)
                $cpuAtExitMs = $process.TotalProcessorTime.TotalMilliseconds
            } catch { }
            if ($timer.Elapsed.TotalSeconds -ge $timeoutSeconds) {
                $process.Kill()
                throw "$variant $scenario timed out after $timeoutSeconds seconds."
            }
            [void]$process.WaitForExit(20)
        }
        $process.WaitForExit()
        $stdoutText = $stdoutTask.GetAwaiter().GetResult()
        if ($scenario -eq 'info' -or $scenario -eq 'search' -or $scenario -eq 'startup') {
            $bytesRead = [Text.Encoding]::UTF8.GetByteCount($stdoutText)
        }
    }

    if (-not $process.HasExited) {
        $process.WaitForExit()
    }
    try {
        $stderrText = $stderrTask.GetAwaiter().GetResult()
    } catch { }
    try {
        $process.Refresh()
        $peakWorkingSet = [Math]::Max($peakWorkingSet, $process.PeakWorkingSet64)
        $cpuAtExitMs = $process.TotalProcessorTime.TotalMilliseconds
    } catch { }
    $exitCode = $process.ExitCode
    $wallMs = [Math]::Round($timer.Elapsed.TotalMilliseconds, 2)
    $fileBytes = if ($outputFile -and (Test-Path -LiteralPath $outputFile -PathType Leaf)) {
        (Get-Item -LiteralPath $outputFile).Length
    } else { 0L }
    $fileHash = if ($scenario -eq 'download' -and $fileBytes -gt 0) {
        (Get-FileHash -LiteralPath $outputFile -Algorithm SHA256).Hash.ToLowerInvariant()
    } else { $null }
    $jsonValid = $null
    if ($scenario -eq 'info' -or $scenario -eq 'search') {
        try {
            $null = $stdoutText | ConvertFrom-Json -ErrorAction Stop
            $jsonValid = $true
        } catch {
            throw "$variant $scenario did not produce valid JSON: $($_.Exception.Message)"
        }
    }

    if (-not $terminatedAtWindow -and $exitCode -ne 0) {
        throw "$variant $scenario failed (exit $exitCode): $stderrText`n$stdoutText"
    }

    [pscustomobject]@{
        variant = $variant
        scenario = $scenario
        wall_ms = $wallMs
        first_byte_ms = $firstByteMs
        first_cluster_marker_ms = $firstClusterMs
        first_cluster_byte_offset = $firstClusterByteOffset
        bytes_stdout = $bytesRead
        output_file_bytes = $fileBytes
        output_sha256 = $fileHash
        json_valid = $jsonValid
        average_bytes_per_second = if ($scenario -eq 'stream' -and $wallMs -gt 0 -and $bytesRead -gt 0) {
            [Math]::Round($bytesRead * 1000 / $wallMs, 2)
        } elseif ($scenario -eq 'download' -and $wallMs -gt 0 -and $fileBytes -gt 0) {
            [Math]::Round($fileBytes * 1000 / $wallMs, 2)
        } else { $null }
        bytes_per_second_after_first_cluster = if ($scenario -eq 'stream' -and $null -ne $firstClusterMs -and
            $wallMs -gt $firstClusterMs -and $null -ne $firstClusterByteOffset) {
            [Math]::Round(($bytesRead - $firstClusterByteOffset) * 1000 / ($wallMs - $firstClusterMs), 2)
        } else { $null }
        cpu_ms = [Math]::Round($cpuAtExitMs, 2)
        peak_working_set_mb = [Math]::Round($peakWorkingSet / 1MB, 2)
        exit_code = $exitCode
        terminated_at_window = $terminatedAtWindow
        stderr = if ($scenario -eq 'stream') { $null } else { $stderrText.Trim() }
    }
}

function Get-FreeLoopbackPort {
    $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
    $listener.Start()
    try { return $listener.LocalEndpoint.Port }
    finally { $listener.Stop() }
}

function Invoke-GatewayCase([string]$variant, [int]$requestIterations) {
    $port = Get-FreeLoopbackPort
    $portText = [string]$port
    $spec = Get-CommandSpec $variant @('serve', '--host', '127.0.0.1', '--port', $portText, '--quiet')
    $startInfo = [Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $spec.FileName
    $startInfo.Arguments = (($spec.Arguments | ForEach-Object { ConvertTo-WindowsArgument ([string]$_) }) -join ' ')
    $startInfo.WorkingDirectory = $repoRoot
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    if ($variant -eq 'Rust') {
        $startInfo.EnvironmentVariables['YTDLM_SABR_PIPELINE_DEPTH'] = [string]$SabrPipelineDepth
        $rustCacheRoot = Join-Path $tempDirectory 'rust-player-cache'
        [void][IO.Directory]::CreateDirectory($rustCacheRoot)
        $startInfo.EnvironmentVariables['YTDLM_CACHE_DIR'] = $rustCacheRoot
    }
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    $client = [System.Net.Http.HttpClient]::new()
    $client.Timeout = [TimeSpan]::FromSeconds(30)
    $startup = [Diagnostics.Stopwatch]::new()
    $startup.Start()
    [void]$process.Start()
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    $baseUrl = "http://127.0.0.1:$port"
    $ready = $false

    try {
        while ($startup.Elapsed.TotalSeconds -lt 30) {
            if ($process.HasExited) { throw "$variant gateway exited during startup." }
            try {
                $health = $client.GetAsync("$baseUrl/health").GetAwaiter().GetResult()
                if ($health.IsSuccessStatusCode) {
                    $ready = $true
                    $health.Dispose()
                    break
                }
                $health.Dispose()
            } catch { }
            Start-Sleep -Milliseconds 50
        }
        if (-not $ready) { throw "$variant gateway did not become ready within 30 seconds." }
        $startupMs = [Math]::Round($startup.Elapsed.TotalMilliseconds, 2)

        $healthMs = [Collections.Generic.List[double]]::new()
        for ($index = 0; $index -lt $requestIterations; $index++) {
            $timer = [Diagnostics.Stopwatch]::StartNew()
            $response = $client.GetAsync("$baseUrl/health").GetAwaiter().GetResult()
            [void]$response.Content.ReadAsByteArrayAsync().GetAwaiter().GetResult()
            $response.Dispose()
            $healthMs.Add([Math]::Round($timer.Elapsed.TotalMilliseconds, 2))
        }

        $infoMs = [Collections.Generic.List[double]]::new()
        $infoUrl = "$baseUrl/info?v=$([Uri]::EscapeDataString($Target))&itag=251&guest=1&speed=$($Speed.Replace(',', '.'))"
        for ($index = 0; $index -lt $requestIterations; $index++) {
            $timer = [Diagnostics.Stopwatch]::StartNew()
            $response = $client.GetAsync($infoUrl).GetAwaiter().GetResult()
            $body = $response.Content.ReadAsStringAsync().GetAwaiter().GetResult()
            if (-not $response.IsSuccessStatusCode) { throw "$variant gateway /info returned $([int]$response.StatusCode): $body" }
            $response.Dispose()
            $infoMs.Add([Math]::Round($timer.Elapsed.TotalMilliseconds, 2))
        }

        $searchMs = [Collections.Generic.List[double]]::new()
        $searchQuery = [Uri]::EscapeDataString('Big Buck Bunny Blender')
        $searchUrl = "$baseUrl/search?q=$searchQuery&limit=5"
        for ($index = 0; $index -lt $requestIterations; $index++) {
            $timer = [Diagnostics.Stopwatch]::StartNew()
            $response = $client.GetAsync($searchUrl).GetAwaiter().GetResult()
            $body = $response.Content.ReadAsStringAsync().GetAwaiter().GetResult()
            if (-not $response.IsSuccessStatusCode) { throw "$variant gateway /search returned $([int]$response.StatusCode): $body" }
            $response.Dispose()
            $searchMs.Add([Math]::Round($timer.Elapsed.TotalMilliseconds, 2))
        }

        $streamUrl = "$baseUrl/stream?v=$([Uri]::EscapeDataString($Target))&itag=251&guest=1&speed=$($Speed.Replace(',', '.'))&speedMode=container"
        $streamHeadersMs = [Collections.Generic.List[double]]::new()
        $streamFirstChunkMs = [Collections.Generic.List[double]]::new()
        $streamFirstChunkBytes = [Collections.Generic.List[int]]::new()
        for ($index = 0; $index -lt $requestIterations; $index++) {
            $streamTimer = [Diagnostics.Stopwatch]::StartNew()
            $streamResponse = $client.GetAsync($streamUrl, [System.Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
            $streamHeadersMs.Add([Math]::Round($streamTimer.Elapsed.TotalMilliseconds, 2))
            if (-not $streamResponse.IsSuccessStatusCode) {
                $body = $streamResponse.Content.ReadAsStringAsync().GetAwaiter().GetResult()
                throw "$variant gateway /stream returned $([int]$streamResponse.StatusCode): $body"
            }
            $streamBody = $streamResponse.Content.ReadAsStreamAsync().GetAwaiter().GetResult()
            $firstBuffer = [byte[]]::new(65536)
            $firstCount = $streamBody.Read($firstBuffer, 0, $firstBuffer.Length)
            $streamFirstChunkMs.Add([Math]::Round($streamTimer.Elapsed.TotalMilliseconds, 2))
            $streamFirstChunkBytes.Add([Math]::Max(0, $firstCount))
            $streamResponse.Dispose()
        }

        $process.Refresh()
        $cpuMs = [Math]::Round($process.TotalProcessorTime.TotalMilliseconds, 2)
        $peakMb = [Math]::Round($process.PeakWorkingSet64 / 1MB, 2)
        [pscustomobject]@{
            variant = $variant
            gateway_startup_until_health_ms = $startupMs
            health_ms = @($healthMs)
            health_median_ms = Get-Median @($healthMs)
            info_ms = @($infoMs)
            info_median_ms = Get-Median @($infoMs)
            search_ms = @($searchMs)
            search_median_ms = Get-Median @($searchMs)
            stream_headers_ms = @($streamHeadersMs)
            stream_headers_median_ms = Get-Median @($streamHeadersMs)
            stream_first_chunk_ms = @($streamFirstChunkMs)
            stream_first_chunk_median_ms = Get-Median @($streamFirstChunkMs)
            stream_first_chunk_bytes = @($streamFirstChunkBytes)
            cpu_ms = $cpuMs
            peak_working_set_mb = $peakMb
        }
    } finally {
        if (-not $process.HasExited) {
            $process.Kill()
            $process.WaitForExit()
        }
        $client.Dispose()
        $process.Dispose()
    }
}

$tempRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$tempDirectory = [IO.Path]::GetFullPath((Join-Path $tempRoot ("ytdlm-perf-" + [Guid]::NewGuid().ToString('N'))))
[void][IO.Directory]::CreateDirectory($tempDirectory)
$results = [Collections.Generic.List[object]]::new()

try {
    Write-Host "Warm-up ($Target, guest itag 251)"
    foreach ($variant in $variants) {
        $warmupArgs = @('info', $Target, '--format', '251', '--guest', '--speed', $Speed, '--quiet', '--json')
        [void](Invoke-ProcessCase $variant 'warmup' $warmupArgs 45)
    }

    $scenarioDefinitions = @(
        [pscustomobject]@{
            Name = 'startup'
            Runs = $Iterations
            Args = { @('--version') }
            WindowMs = 0
        },
        [pscustomobject]@{
            Name = 'info'
            Runs = $Iterations
            Args = { @('info', $Target, '--format', '251', '--guest', '--speed', $Speed, '--quiet', '--json') }
            WindowMs = 0
        },
        [pscustomobject]@{
            Name = 'search'
            Runs = $Iterations
            Args = { @('search', 'Big Buck Bunny Blender', '--limit', '5', '--quiet', '--json') }
            WindowMs = 0
        },
        [pscustomobject]@{
            Name = 'stream'
            Runs = $Iterations
            Args = { @('stream', $Target, '--format', '251', '--guest', '--speed', $Speed, '--quiet', '--output', '-') }
            WindowMs = $StreamSeconds * 1000
        },
        [pscustomobject]@{
            Name = 'download'
            Runs = $DownloadIterations
            Args = { param($path) @('download', $Target, '--format', '251', '--guest', '--speed', $Speed, '--quiet', '--output', $path) }
            WindowMs = 0
        }
    )

    foreach ($scenario in $scenarioDefinitions) {
        for ($run = 1; $run -le $scenario.Runs; $run++) {
            $runOrder = if ($variants.Count -eq 2 -and $run % 2 -eq 0) { @('Rust', 'JavaScript') } else { $variants }
            foreach ($variant in $runOrder) {
                $outputFile = $null
                if ($scenario.Name -eq 'download') {
                    $outputFile = Join-Path $tempDirectory "$variant-$run.webm"
                    $arguments = & $scenario.Args $outputFile
                } else {
                    $arguments = & $scenario.Args
                }
                Write-Host ("{0} {1} run {2}/{3}" -f $variant, $scenario.Name, $run, $scenario.Runs)
                $result = Invoke-ProcessCase $variant $scenario.Name $arguments 180 $scenario.WindowMs $outputFile
                if ($scenario.Name -eq 'stream' -and ($result.bytes_stdout -le 0 -or $null -eq $result.first_cluster_marker_ms)) {
                    throw "$variant stream produced no complete WebM Cluster during run $run."
                }
                if ($scenario.Name -eq 'download' -and $result.output_file_bytes -le 0) {
                    throw "$variant download produced an empty output file during run $run."
                }
                $result | Add-Member -NotePropertyName run -NotePropertyValue $run
                $results.Add($result)
            }
        }
    }

    $gatewayResults = [Collections.Generic.List[object]]::new()
    foreach ($variant in $variants) {
        Write-Host "$variant gateway (startup, health, info, stream)"
        $gatewayResults.Add((Invoke-GatewayCase $variant $GatewayIterations))
    }

    $summary = foreach ($group in ($results | Group-Object variant, scenario)) {
        $ordered = @($group.Group | Sort-Object wall_ms)
        [pscustomobject]@{
            variant = $group.Group[0].variant
            scenario = $group.Group[0].scenario
            samples = $ordered.Count
            max_wall_ms = $ordered[-1].wall_ms
            max_first_byte_ms = ($group.Group | Measure-Object first_byte_ms -Maximum).Maximum
            max_first_cluster_marker_ms = ($group.Group | Measure-Object first_cluster_marker_ms -Maximum).Maximum
            min_bytes_per_second_after_first_cluster = ($group.Group | Measure-Object bytes_per_second_after_first_cluster -Minimum).Minimum
            min_bytes_per_second = ($group.Group | Measure-Object average_bytes_per_second -Minimum).Minimum
            median_wall_ms = Get-Median @($group.Group | ForEach-Object { $_.wall_ms })
            median_first_byte_ms = Get-Median @($group.Group | ForEach-Object { $_.first_byte_ms })
            median_first_cluster_marker_ms = Get-Median @($group.Group | ForEach-Object { $_.first_cluster_marker_ms })
            median_bytes_per_second = Get-Median @($group.Group | ForEach-Object { $_.average_bytes_per_second })
            median_bytes_per_second_after_first_cluster = Get-Median @($group.Group | ForEach-Object { $_.bytes_per_second_after_first_cluster })
            median_cpu_ms = Get-Median @($group.Group | ForEach-Object { $_.cpu_ms })
            median_peak_working_set_mb = Get-Median @($group.Group | ForEach-Object { $_.peak_working_set_mb })
            download_bytes = if ($group.Group[0].scenario -eq 'download') { $group.Group[0].output_file_bytes } else { $null }
            download_sha256 = if ($group.Group[0].scenario -eq 'download') { $group.Group[0].output_sha256 } else { $null }
            download_size_consistent = if ($group.Group[0].scenario -eq 'download') {
                @($group.Group | ForEach-Object { $_.output_file_bytes } | Sort-Object -Unique).Count -eq 1
            } else { $null }
            download_sha256_consistent = if ($group.Group[0].scenario -eq 'download') {
                @($group.Group | ForEach-Object { $_.output_sha256 } | Sort-Object -Unique).Count -eq 1
            } else { $null }
        }
    }

    $comparison = @()
    $gatewayComparison = $null
    if ($variants.Count -eq 2) {
        foreach ($scenarioName in @($summary | Select-Object -ExpandProperty scenario -Unique)) {
            $javascriptSummary = $summary | Where-Object { $_.variant -eq 'JavaScript' -and $_.scenario -eq $scenarioName }
            $rustSummary = $summary | Where-Object { $_.variant -eq 'Rust' -and $_.scenario -eq $scenarioName }
            $metrics = [ordered]@{
                wall_ms = Compare-Metric $javascriptSummary.median_wall_ms $rustSummary.median_wall_ms
                first_byte_ms = Compare-Metric $javascriptSummary.median_first_byte_ms $rustSummary.median_first_byte_ms
                first_cluster_marker_ms = Compare-Metric $javascriptSummary.median_first_cluster_marker_ms $rustSummary.median_first_cluster_marker_ms
                average_bytes_per_second = Compare-Metric $javascriptSummary.median_bytes_per_second $rustSummary.median_bytes_per_second
                bytes_per_second_after_first_cluster = Compare-Metric $javascriptSummary.median_bytes_per_second_after_first_cluster $rustSummary.median_bytes_per_second_after_first_cluster
                cpu_ms = Compare-Metric $javascriptSummary.median_cpu_ms $rustSummary.median_cpu_ms
                peak_working_set_mb = Compare-Metric $javascriptSummary.median_peak_working_set_mb $rustSummary.median_peak_working_set_mb
            }
            $comparison += [pscustomobject]@{
                scenario = $scenarioName
                metrics = [pscustomobject]$metrics
                download_sizes_match = if ($scenarioName -eq 'download') {
                    $javascriptSummary.download_bytes -eq $rustSummary.download_bytes
                } else { $null }
                download_sha256_match = if ($scenarioName -eq 'download') {
                    $javascriptSummary.download_sha256 -eq $rustSummary.download_sha256
                } else { $null }
            }
        }

        $javascriptGateway = $gatewayResults | Where-Object { $_.variant -eq 'JavaScript' }
        $rustGateway = $gatewayResults | Where-Object { $_.variant -eq 'Rust' }
        if ($javascriptGateway -and $rustGateway) {
            $gatewayComparison = [pscustomobject]@{
                gateway_startup_until_health_ms = Compare-Metric $javascriptGateway.gateway_startup_until_health_ms $rustGateway.gateway_startup_until_health_ms
                health_ms = Compare-Metric $javascriptGateway.health_median_ms $rustGateway.health_median_ms
                info_ms = Compare-Metric $javascriptGateway.info_median_ms $rustGateway.info_median_ms
                search_ms = Compare-Metric $javascriptGateway.search_median_ms $rustGateway.search_median_ms
                stream_headers_ms = Compare-Metric $javascriptGateway.stream_headers_median_ms $rustGateway.stream_headers_median_ms
                stream_first_chunk_ms = Compare-Metric $javascriptGateway.stream_first_chunk_median_ms $rustGateway.stream_first_chunk_median_ms
                cpu_ms = Compare-Metric $javascriptGateway.cpu_ms $rustGateway.cpu_ms
                peak_working_set_mb = Compare-Metric $javascriptGateway.peak_working_set_mb $rustGateway.peak_working_set_mb
            }
        }
    }

    $report = [pscustomobject]@{
        schema = 'ytdlm-performance-v1'
        generated_at_utc = [DateTime]::UtcNow.ToString('o')
        target = $Target
        format = 251
        guest = $true
        speed = $Speed.Replace(',', '.')
        stream_window_seconds = $StreamSeconds
        sabr_pipeline_depth = $SabrPipelineDepth
        node_version = (& $nodeCommand --version).Trim()
        rust_version = (& rustc --version).Trim()
        ffmpeg_available = [bool](Get-Command ffmpeg.exe -ErrorAction SilentlyContinue)
        host = [pscustomobject]@{
            os = [Environment]::OSVersion.VersionString
            architecture = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
            processor_count = [Environment]::ProcessorCount
        }
        method = "One warm-up per implementation; paired runs alternate implementation order; elapsed times include process startup and YouTube/network latency; Rust SABR pipeline depth is $SabrPipelineDepth; Rust cache is isolated to this benchmark and shared across its subprocesses."
        summary = @($summary)
        comparison = @($comparison)
        samples = @($results)
        gateway = @($gatewayResults)
        gateway_comparison = $gatewayComparison
    }

    $json = $report | ConvertTo-Json -Depth 8
    if ($OutputPath) {
        $resolvedOutput = [IO.Path]::GetFullPath($OutputPath)
        $outputParent = Split-Path -Parent $resolvedOutput
        if ($outputParent) { [void][IO.Directory]::CreateDirectory($outputParent) }
        [IO.File]::WriteAllText($resolvedOutput, $json, [Text.UTF8Encoding]::new($false))
        Write-Host "Results written to $resolvedOutput"
    }
    $report.summary | Format-Table -AutoSize
    if (-not $OutputPath) {
        Write-Output $json
    }
} finally {
    $resolvedTempRoot = [IO.Path]::GetFullPath($tempRoot).TrimEnd('\') + '\'
    $resolvedTempDirectory = [IO.Path]::GetFullPath($tempDirectory)
    if ($resolvedTempDirectory.StartsWith($resolvedTempRoot, [StringComparison]::OrdinalIgnoreCase)) {
        Remove-Item -LiteralPath $resolvedTempDirectory -Recurse -Force -ErrorAction SilentlyContinue
    }
}

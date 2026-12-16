param(
    [Parameter(Mandatory)][string]$OutputDirectory,
    [Parameter(Mandatory)][string]$RustWorker,
    [string]$BaselineWorker,
    [ValidateRange(3,12)][int]$Samples=5
)
$ErrorActionPreference='Stop'
$root=[IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$out=[IO.Path]::GetFullPath($OutputDirectory)
$node=(Get-Command node -ErrorAction Stop).Source
$js=Join-Path $PSScriptRoot 'offline-resources.cjs'
$rows=[System.Collections.Generic.List[object]]::new()
$workloads=@(
    @{test='stream';clusters=72;iterations=512},
    @{test='seekable';clusters=18;iterations=384},
    @{test='seekable';clusters=72;iterations=96},
    @{test='seekable';clusters=288;iterations=24}
)
$engines=[ordered]@{js=$node;rust=[IO.Path]::GetFullPath($RustWorker)}
if($BaselineWorker){$engines['before']=[IO.Path]::GetFullPath($BaselineWorker)}
foreach($file in $engines.Values){if (!(Test-Path -LiteralPath $file -PathType Leaf)){throw "Missing worker: $file"}}

function Read-Worker($worker, [string]$prefix) {
    $result=$worker.StandardOutput.ReadLineAsync()
    if(!$result.Wait(60000)){throw 'Output from local benchmark worker timed out'}
    $line=$result.Result
    if($null -eq $line -or !$line.StartsWith($prefix)){throw "Invalid reply from local worker: $line"}
    return $line.Substring($prefix.Length) | ConvertFrom-Json
}

function Invoke-ResourceTrial($engine,$workload,$inputFile,$round) {
    $info=[Diagnostics.ProcessStartInfo]::new($engines[$engine])
    $info.WorkingDirectory=$root
    $info.UseShellExecute=$false
    $info.CreateNoWindow=$true
    $info.RedirectStandardInput=$true
    $info.RedirectStandardOutput=$true
    $info.RedirectStandardError=$true
    foreach($key in @($info.Environment.Keys)){
        if($key.StartsWith('YTDLM_',[StringComparison]::OrdinalIgnoreCase)){[void]$info.Environment.Remove($key)}
    }
    if($engine -eq 'js'){$info.ArgumentList.Add($js)}
    foreach($arg in @($inputFile,[string]$workload.test,[string]$workload.iterations)){$info.ArgumentList.Add($arg)}
    $child=[Diagnostics.Process]::Start($info)
    $errors=$child.StandardError.ReadToEndAsync()
    try{
        $ready=Read-Worker $child 'READY '
        if($ready.iterations -ne $workload.iterations -or $ready.case -ne $workload.test){throw 'Wrong benchmark workload'}
        $child.Refresh()
        $cpu0=$child.TotalProcessorTime.TotalMilliseconds
        $rss0=$child.WorkingSet64
        $child.StandardInput.WriteLine('go')
        $child.StandardInput.Flush()
        $stats=Read-Worker $child 'DONE '
        $child.Refresh()
        $cpu1=$child.TotalProcessorTime.TotalMilliseconds
        $peak=$child.PeakWorkingSet64
        $rss=$child.WorkingSet64
        $private=$child.PrivateMemorySize64
        $child.StandardInput.WriteLine('exit')
        $child.StandardInput.Flush()
        if(!$child.WaitForExit(10000)){throw 'Benchmark worker did not exit after stop'}
        if($child.ExitCode -ne 0){throw "Benchmark worker exited with $($child.ExitCode): $($errors.Result)"}
        if($cpu1 -lt $cpu0 -or $peak -le 0 -or $rss -le 0){throw 'Windows did not provide valid process accounting'}
        return [pscustomobject]@{
            engine=$engine; workload=$workload.test; clusters=$workload.clusters; run=$round
            iterations=$workload.iterations; fixture_bytes=(Get-Item -LiteralPath $inputFile).Length
            hash=$ready.hash; wall_ms=$stats.wall_ms; cpu_ms=$cpu1-$cpu0
            peak_working_set_bytes=$peak; post_working_set_bytes=$rss; ready_working_set_bytes=$rss0
            post_private_bytes=$private
        }
    } catch {
        if($child.HasExited){Write-Warning $errors.Result}
        throw
    } finally {
        if(!$child.HasExited){$child.Kill();$child.WaitForExit()}
        $child.Dispose()
    }
}

if(!(Test-Path -LiteralPath $out)){New-Item -ItemType Directory -Path $out | Out-Null}
foreach($clusters in @(18,72,288)){
    $fixture=Join-Path $out "fixture-$clusters.bin"
    if(Test-Path -LiteralPath $fixture){throw "Fixture already exists: $fixture"}
    & $node $js --fixture $fixture $clusters
    if($LASTEXITCODE){throw 'Fixture generation failed'}
}
$keys=@($engines.Keys)
foreach($w in $workloads){
    $fixture=Join-Path $out "fixture-$($w.clusters).bin"
    [Console]::Error.WriteLine("Process accounting: $($w.test), $($w.clusters) clusters, $Samples rounds")
    $expected=$null
    for($round=0;$round -lt $Samples;$round++){
        for($index=0;$index -lt $keys.Count;$index++){
            $engine=$keys[($index+$round)%$keys.Count]
            $row=Invoke-ResourceTrial $engine $w $fixture ($round+1)
            if($expected -and $expected -ne $row.hash){throw 'Different output checksums'}
            $expected=$row.hash
            $rows.Add($row)
        }
    }
}
@{
  unit='milliseconds and bytes'
  accounting='Windows System.Diagnostics.Process: aggregate user+kernel CPU delta, OS lifetime peak working set, point-in-time working set and private bytes'
  samples=$Samples
  runs=$rows
} | ConvertTo-Json -Depth 8

# Test the same -From entry point used to summarise a saved run. No game or diagnostics build needed.
$bench = Join-Path (Split-Path $PSScriptRoot) 'bench.ps1'

Describe 'bench crash records' {
    BeforeEach {
        $run = Join-Path $TestDrive ([guid]::NewGuid().ToString())
        $data = Join-Path $run 'data\7952987A'
        New-Item -ItemType Directory -Force $data | Out-Null
        Set-Content (Join-Path $run 'summary.json') '{"label":"fixture","switches":{}}'
        Set-Content (Join-Path $run 'darner.log') ('2026-11-28T12:00:00Z  INFO darner_gpu::host: ' +
            '30.0 fps, 33.3 ms/frame (1.0 preparing: copies 0.0 ms 0.0 MB, textures 0.0 ms 0.0 MB; ' +
            '0.0 on the GPU; 0.0 copying back 0.0 MB), 900 draws/frame, dropped 0 draws or dispatches (0 being made)')
    }

    It 'counts new record headers for the play process and leaves out copied history' {
        Set-Content (Join-Path $run 'darner.out.txt') 'Log: C:\example\darner-play-20261128-120000-4196.log'
        $start = [DateTimeOffset]::Parse('2026-11-28T12:00:00Z').ToUnixTimeSeconds()
        Set-Content (Join-Path $data 'crashes.log') @(
            "unix time $($start - 1), process 4196", 'older use of the same PID',
            "unix time $start, process 9000", 'another process',
            "unix time $start, process 4196", 'failure', 'second line of the same failure',
            "unix time $($start + 1), process 4196", 'another record')
        & $bench -From $run -Warmup 0 -Seconds 1 6>$null
        (Get-Content (Join-Path $run 'summary.json') -Raw | ConvertFrom-Json).crashes | Should Be 2
    }

    It 'reports an unknown count when an old run has records but no play process identity' {
        Set-Content (Join-Path $data 'crashes.log') @('unix time 1, process 4196', 'failure')
        & $bench -From $run -Warmup 0 -Seconds 1 6>$null
        $summary = Get-Content (Join-Path $run 'summary.json') -Raw | ConvertFrom-Json
        ($null -eq $summary.crashes) | Should Be $true
        $summary.notes -join ' ' | Should Match 'play log name for this run is unknown'
    }

    It 'keeps the original upper bound on repeated summaries after a PID is reused' {
        Set-Content (Join-Path $run 'darner.out.txt') 'Log: C:\example\darner-play-20261128-120000-4196.log'
        $start = [DateTimeOffset]::Parse('2026-11-28T12:00:00Z')
        $time = $start.ToUnixTimeSeconds()
        $summaryFile = Get-Item -LiteralPath (Join-Path $run 'summary.json')
        $summaryFile.LastWriteTimeUtc = $start.AddSeconds(3).UtcDateTime
        $file = Join-Path $data 'crashes.log'
        Set-Content $file "unix time $($time + 2), process 4196"
        & $bench -From $run -Warmup 0 -Seconds 1 6>$null
        Add-Content $file "unix time $($time + 86400), process 4196"
        & $bench -From $run -Warmup 0 -Seconds 1 6>$null
        $summary = Get-Content $summaryFile.FullName -Raw | ConvertFrom-Json
        $summary.crashes | Should Be 1
        $summary.crash_cutoff_unix | Should Be ($time + 3)
    }

    It 'reports zero when there is no crash log' {
        & $bench -From $run -Warmup 0 -Seconds 1 6>$null
        $summary = Get-Content (Join-Path $run 'summary.json') -Raw | ConvertFrom-Json
        ($null -ne $summary.crashes -and $summary.crashes -eq 0) | Should Be $true
    }
}

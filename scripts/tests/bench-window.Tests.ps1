# The offline -From path, with synthetic framelog batches. No game or diagnostics build.
$bench = Join-Path (Split-Path -Parent $PSScriptRoot) 'bench.ps1'

Describe 'Per-frame percentiles in the requested benchmark window' {
    BeforeEach {
        $world = '2026-01-01T00:00:00Z  INFO darner_gpu::host: 10.0 fps, 100.0 ms/frame (1.0 preparing: copies 1.0 ms 1.0 MB, textures 1.0 ms 1.0 MB; 1.0 on the GPU; 1.0 copying back 1.0 MB), 500 draws/frame, dropped 0 draws or dispatches (0 being made)'
        $plain = ((@('1000') * 50) -join ' ')
        # A one-second stall before the requested window, in a batch printed inside it.
        $stall = '10000 ' + ((@('1000') * 40) -join ' ')
        $batch = '2026-01-01T00:00:{0}Z  INFO darner_gpu::framelog: frame times: {1} frames in 5.0 s (0 not kept): shortest 100.0 ms; each (0.1 ms): {2}'
        $log = @($world, ($batch -f '00', 50, $plain), ($batch -f '05', 41, $stall), ($batch -f '10', 50, $plain))
        Set-Content -LiteralPath (Join-Path $TestDrive 'summary.json') -Value '{"label":"window","switches":{}}'
    }

    It 'excludes an earlier stall in a batch printed in the window' {
        Set-Content -LiteralPath (Join-Path $TestDrive 'darner.log') -Value $log
        & $bench -From $TestDrive -Warmup 4 -Seconds 2 6>$null
        $result = Get-Content -Raw (Join-Path $TestDrive 'summary.json') | ConvertFrom-Json
        $result.p99_ms | Should Be 100
        $result.frames | Should BeGreaterThan 0
        $result.frames | Should BeLessThan 21
    }

    It 'keeps known intervals when both window boundaries fall between batch reports' {
        Set-Content -LiteralPath (Join-Path $TestDrive 'darner.log') -Value $log
        & $bench -From $TestDrive -Warmup 6 -Seconds 2 6>$null
        $result = Get-Content -Raw (Join-Path $TestDrive 'summary.json') | ConvertFrom-Json
        $result.p99_ms | Should Be 100
        $result.frames | Should BeGreaterThan 15
        $result.frames | Should BeLessThan 21
        ($result.notes -join ' ') | Should Match 'boundary intervals'
    }

    It 'keeps the window when a later batch repeats or goes backwards beyond its end' {
        foreach ($tail in '20', '15', '12') {
            $lines = $log + ($batch -f '15', 50, $plain) + ($batch -f $tail, 50, $plain)
            Set-Content -LiteralPath (Join-Path $TestDrive 'darner.log') -Value $lines
            & $bench -From $TestDrive -Warmup 6 -Seconds 2 6>$null
            $result = Get-Content -Raw (Join-Path $TestDrive 'summary.json') | ConvertFrom-Json
            $result.frames | Should Be 17
            $result.p99_ms | Should Be 100
        }
    }

    It 'keeps the window ending at a report when the following batch is missing' {
        foreach ($nextReport in '15', '20') {
            $lines = $log + ($batch -f $nextReport, 50, $plain)
            Set-Content -LiteralPath (Join-Path $TestDrive 'darner.log') -Value $lines
            & $bench -From $TestDrive -Warmup 6 -Seconds 4 6>$null
            $result = Get-Content -Raw (Join-Path $TestDrive 'summary.json') | ConvertFrom-Json
            $result.frames | Should Be 38
            $result.p99_ms | Should Be 100
        }
    }

    It 'withholds the percentile when the batch ending at the cutoff is missing' {
        $lines = $log[0..2] + ($batch -f '15', 50, $plain) + ($batch -f '20', 50, $plain)
        Set-Content -LiteralPath (Join-Path $TestDrive 'darner.log') -Value $lines
        & $bench -From $TestDrive -Warmup 6 -Seconds 4 6>$null
        $result = Get-Content -Raw (Join-Path $TestDrive 'summary.json') | ConvertFrom-Json
        $result.frames | Should Be 0
        $result.p99_ms | Should BeNullOrEmpty
    }

    It 'withholds the percentile if a later timestamp crosses back into the window' {
        $lines = $log + ($batch -f '15', 50, $plain) + ($batch -f '15', 50, $plain) + ($batch -f '07', 50, $plain)
        Set-Content -LiteralPath (Join-Path $TestDrive 'darner.log') -Value $lines
        & $bench -From $TestDrive -Warmup 6 -Seconds 2 6>$null
        $result = Get-Content -Raw (Join-Path $TestDrive 'summary.json') | ConvertFrom-Json
        $result.frames | Should Be 0
        $result.p99_ms | Should BeNullOrEmpty
        ($result.notes -join ' ') | Should Match 'timestamps went backwards or repeated'
    }

    It 'withholds the percentile when the batch reports lost intervals' {
        $log[-1] = $log[-1].Replace('0 not kept', '1 not kept')
        Set-Content -LiteralPath (Join-Path $TestDrive 'darner.log') -Value $log
        & $bench -From $TestDrive -Warmup 6 -Seconds 2 6>$null
        $result = Get-Content -Raw (Join-Path $TestDrive 'summary.json') | ConvertFrom-Json
        $result.frames | Should Be 0
        $result.p99_ms | Should BeNullOrEmpty
        ($result.notes -join ' ') | Should Match 'missing frame times'
    }

    It 'withholds the percentile when wall time differs from elapsed batch time' {
        $log[-1] = $log[-1].Replace('00:00:10Z', '00:00:12Z')
        Set-Content -LiteralPath (Join-Path $TestDrive 'darner.log') -Value $log
        & $bench -From $TestDrive -Warmup 6 -Seconds 2 6>$null
        $result = Get-Content -Raw (Join-Path $TestDrive 'summary.json') | ConvertFrom-Json
        $result.frames | Should Be 0
        ($result.notes -join ' ') | Should Match 'inconsistent clocks'
    }

    It 'shows boundary notes and identifies older summaries in the comparison' {
        Set-Content -LiteralPath (Join-Path $TestDrive 'darner.log') -Value $log
        & $bench -From $TestDrive -Warmup 6 -Seconds 2 6>$null
        $older = New-Item -ItemType Directory -Path (Join-Path $TestDrive 'older')
        Set-Content -LiteralPath (Join-Path $older.FullName 'summary.json') -Value '{"label":"old","p99_ms":90}'
        $comparison = (& $bench -Compare @($TestDrive, $older.FullName)) -join "`n"
        $comparison | Should Match 'window: frame percentiles omit boundary intervals'
        $comparison | Should Match 'old: older percentile summary'
    }
}

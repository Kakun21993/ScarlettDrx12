# Exercise the offline report as a user would, with synthetic log lines in Pester's TestDrive.
$bench = Join-Path (Split-Path -Parent $PSScriptRoot) 'bench.ps1'

Describe 'DLSS and frame generation in the benchmark Markdown summary' {
    $dlss = 'darner_gpu::streamline: DLSS per frame: 1.0 upscalings by DLSS'
    $dlssZero = 'darner_gpu::streamline: DLSS per frame: 0.0 upscalings by DLSS'
    $fg = 'darner_gpu::streamline: DLSS Frame Generation: 2 presents with it on, 3 off, 4 frames shown by it'
    $fgZero = 'darner_gpu::streamline: DLSS Frame Generation: 0 presents with it on, 0 off, 0 frames shown by it'
    $timings = 'darner_gpu::framelog: frame times: 1 frames in 5.0 s (0 not kept): shortest 10.0 ms; each (0.1 ms): 100'
    $dlssText = '- DLSS upscalings per frame (median) 1'
    $fgText = 'frame generation: 2 presents on, 3 off, 4 frames shown by it'

    It 'reports <case> in the selected window' -TestCases @(
        @{ case = 'DLSS alone'; samples = @($dlss); expected = $dlssText }
        @{ case = 'FG alone'; samples = @($fg); expected = "- $fgText" }
        @{ case = 'zero DLSS'; samples = @($dlssZero); expected = '- DLSS upscalings per frame (median) 0' }
        @{ case = 'zero FG'; samples = @($fgZero); expected = '- frame generation: 0 presents on, 0 off, 0 frames shown by it' }
        @{ case = 'both without frame times'; samples = @($dlss, $fg); expected = "$dlssText; $fgText" }
        @{ case = 'both with frame times'; samples = @($dlss, $fg, $timings); expected = "$dlssText; $fgText" }
        @{ case = 'neither'; samples = @($timings); expected = '' }
    ) {
        param($case, $samples, $expected)

        $log = @(
            '2026-01-01T00:00:00Z  INFO darner_gpu::host: 10.0 fps, 100.0 ms/frame (1.0 preparing: copies 1.0 ms 1.0 MB, textures 1.0 ms 1.0 MB; 1.0 on the GPU; 1.0 copying back 1.0 MB), 500 draws/frame, dropped 0 draws or dispatches (0 being made)'
            '2026-01-01T00:00:01Z  INFO darner_gpu::streamline: DLSS per frame: 99.0 upscalings by DLSS'
            foreach ($sample in $samples) { "2026-01-01T00:00:03Z  INFO $sample" }
            '2026-01-01T00:00:05Z  INFO darner_gpu::streamline: DLSS Frame Generation: 99 presents with it on, 99 off, 99 frames shown by it'
        )
        Set-Content -LiteralPath (Join-Path $TestDrive 'darner.log') -Value $log
        Set-Content -LiteralPath (Join-Path $TestDrive 'summary.json') -Value '{"label":"telemetry","switches":{}}'
        & $bench -From $TestDrive -Warmup 2 -Seconds 2 6>$null

        $lines = Get-Content -LiteralPath (Join-Path $TestDrive 'summary.md')
        (($lines -match '^- (DLSS upscalings|frame generation:)') -join "`n") | Should Be $expected
    }
}

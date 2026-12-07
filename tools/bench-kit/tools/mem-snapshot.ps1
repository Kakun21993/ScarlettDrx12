# mem-snapshot.ps1 [-Label text] [-Also name]: one line on what holds memory right now, to print next to a benchmark's
# scorecard: free physical RAM, system commit, the game's memory and its use of the card's own memory.
# -Also <process name> (for example a browser left open) adds that program's processes as a second column.
# Reads only; closes nothing.
param([string]$Label = '', [string]$Also = '')
$os = Get-CimInstance Win32_OperatingSystem
$freeGB = [Math]::Round($os.FreePhysicalMemory / 1MB, 1)
$totalGB = [Math]::Round($os.TotalVisibleMemorySize / 1MB, 1)
$commitGB = [Math]::Round(($os.TotalVirtualMemorySize - $os.FreeVirtualMemory) / 1MB, 1)
$limitGB = [Math]::Round($os.TotalVirtualMemorySize / 1MB, 1)
function Sum($name) {
    $p = @(Get-Process $name -ErrorAction SilentlyContinue)
    [pscustomobject]@{ n = $p.Count; ids = @($p.Id)
        ws = [Math]::Round((($p | Measure-Object WorkingSet64 -Sum).Sum) / 1GB, 2)
        priv = [Math]::Round((($p | Measure-Object PrivateMemorySize64 -Sum).Sum) / 1GB, 2) }
}
$game = Sum 'darner'
# The card's own memory per process (the same numbers Task Manager shows as "dedicated GPU memory").
$card = @{}
try {
    (Get-Counter '\GPU Process Memory(*)\Dedicated Usage' -ErrorAction Stop).CounterSamples | ForEach-Object {
        if ($_.InstanceName -match 'pid_(\d+)_') { $card[[int]$Matches[1]] += $_.CookedValue }
    }
} catch { $card = $null }
function Card($ids) { if ($null -eq $card) { 'n/a' } else { $s = 0; foreach ($i in $ids) { $s += $card[[int]$i] }; '{0:N0} MB' -f ($s / 1MB) } }
$allCard = if ($null -eq $card) { 'n/a' } else { '{0:N0} MB' -f ((($card.Values | Measure-Object -Sum).Sum) / 1MB) }
$alsoText = ''
if ($Also) { $o = Sum $Also; $alsoText = ' | {0} ({1} processes): {2} GB in RAM, {3} GB private, card {4}' -f $Also, $o.n, $o.ws, $o.priv, (Card $o.ids) }
'{0:HH:mm:ss} {1} | RAM free {2} of {3} GB | system commit {4} of {5} GB | game: {6} GB in RAM, {7} GB private, card {8}{9} | card, all programs: {10}' -f `
    (Get-Date), $Label, $freeGB, $totalGB, $commitGB, $limitGB, $game.ws, $game.priv, (Card $game.ids), $alsoText, $allCard

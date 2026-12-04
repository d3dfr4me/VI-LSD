param([int]$Vpid, [string]$OutCsv)
$counters = @(
    '\Memory\Pages Input/sec',
    '\Memory\Page Reads/sec',
    '\Memory\Pages Output/sec',
    '\Memory\Available MBytes',
    '\Memory\Committed Bytes',
    '\GPU Adapter Memory(*)\Shared Usage',
    '\GPU Adapter Memory(*)\Dedicated Usage'
)
'ts_utc,pages_in_s,page_reads_s,pages_out_s,avail_mb,commit_gb,v_ws_mb,v_priv_mb,gpu_shared_mb,gpu_ded_mb' | Set-Content -Path $OutCsv -Encoding UTF8
Get-Counter -Counter $counters -SampleInterval 1 -Continuous | ForEach-Object {
    $ts = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
    $pi = 0.0; $pr = 0.0; $po = 0.0; $av = 0.0; $cm = 0.0; $gs = 0.0; $gd = 0.0
    foreach ($s in $_.CounterSamples) {
        $p = $s.Path.ToLower()
        $v = [double]$s.CookedValue
        if ($p -like '*\memory\pages input/sec') { $pi = $v }
        elseif ($p -like '*\memory\page reads/sec') { $pr = $v }
        elseif ($p -like '*\memory\pages output/sec') { $po = $v }
        elseif ($p -like '*\memory\available mbytes') { $av = $v }
        elseif ($p -like '*\memory\committed bytes') { $cm = $v / 1GB }
        elseif ($p -like '*\shared usage') { $gs += $v / 1MB }
        elseif ($p -like '*\dedicated usage') { $gd += $v / 1MB }
    }
    $ws = 0.0; $priv = 0.0
    try {
        $proc = Get-Process -Id $Vpid -ErrorAction Stop
        $ws = $proc.WorkingSet64 / 1MB
        $priv = $proc.PrivateMemorySize64 / 1MB
    } catch {}
    ('{0},{1:F1},{2:F1},{3:F1},{4:F1},{5:F2},{6:F1},{7:F1},{8:F1},{9:F1}' -f $ts,$pi,$pr,$po,$av,$cm,$ws,$priv,$gs,$gd) | Add-Content -Path $OutCsv -Encoding UTF8
}

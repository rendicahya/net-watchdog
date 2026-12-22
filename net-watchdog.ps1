# Net watchdog: cek internet tiap 20 detik; jika putus, pulihkan LAN & Wi-Fi
# (setara cabut-pasang kabel). Dijalankan sebagai SYSTEM via Task Scheduler.
$log = Join-Path $PSScriptRoot 'net-watchdog.log'
function Write-Log($m) {
    "$(Get-Date -Format 'yyyy-MM-dd HH:mm:ss')  $m" | Add-Content $log
    if ((Get-Item $log).Length -gt 1MB) { Move-Item $log "$log.old" -Force }
}
function Test-Internet {
    foreach ($h in '1.1.1.1', '8.8.8.8') {
        if (Test-Connection $h -Count 1 -TimeoutSeconds 2 -Quiet -ErrorAction SilentlyContinue) { return $true }
    }
    return $false
}

$fails = 0; $stage = 0
Write-Log 'Watchdog mulai'
while ($true) {
    if (Test-Internet) {
        if ($fails -gt 0) { Write-Log "Internet kembali (setelah $fails cek gagal)" }
        $fails = 0; $stage = 0
    } else {
        $fails++
        # 2 kali gagal (~40 dtk) -> perbarui DHCP & DNS
        if ($fails -ge 2 -and $stage -eq 0) {
            Write-Log 'Internet putus: release/renew DHCP'
            ipconfig /release *> $null; ipconfig /renew *> $null; ipconfig /flushdns *> $null
            $stage = 1
        }
        # 4 kali gagal -> restart adapter (seperti cabut-pasang kabel)
        elseif ($fails -ge 4 -and $stage -eq 1) {
            Write-Log 'Masih putus: restart adapter Ethernet & Wi-Fi'
            Get-NetAdapter -Physical | Where-Object { $_.MediaType -in '802.3', 'Native 802.11' } | ForEach-Object {
                Restart-NetAdapter -Name $_.Name -Confirm:$false -ErrorAction SilentlyContinue
            }
            Start-Sleep 10
            netsh wlan connect name=(netsh wlan show profiles | Select-String 'All User Profile\s*:\s*(.+)$' |
                Select-Object -First 1).Matches.Groups[1].Value.Trim() *> $null
            $stage = 2
        }
        # Setelah itu, ulangi restart adapter tiap ~3 menit selama masih putus
        elseif ($stage -eq 2 -and $fails % 9 -eq 0) {
            $stage = 1; $fails = 3
        }
    }
    Start-Sleep 20
}

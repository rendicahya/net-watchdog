# Jalankan SEKALI sebagai Administrator.
$script = Join-Path $PSScriptRoot 'net-watchdog.ps1'
$pwsh = (Get-Command pwsh).Source

# 1. Matikan hemat daya pada adapter (penyebab umum adapter "tidur" dan tidak bangun)
Get-NetAdapter -Physical | ForEach-Object {
    Disable-NetAdapterPowerManagement -Name $_.Name -ErrorAction SilentlyContinue
}
# 2. Semua profil Wi-Fi tersimpan: auto-connect
netsh wlan show profiles | Select-String 'All User Profile\s*:\s*(.+)$' | ForEach-Object {
    netsh wlan set profileparameter name="$($_.Matches.Groups[1].Value.Trim())" connectionmode=auto | Out-Null
}
# 3. Scheduled task: jalan saat boot sebagai SYSTEM, restart otomatis jika berhenti
$action   = New-ScheduledTaskAction -Execute $pwsh -Argument "-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$script`""
$trigger  = New-ScheduledTaskTrigger -AtStartup
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit 0 -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
Register-ScheduledTask -TaskName 'NetWatchdog' -Action $action -Trigger $trigger -Settings $settings -User 'SYSTEM' -RunLevel Highest -Force | Out-Null
Start-ScheduledTask -TaskName 'NetWatchdog'
Write-Host 'NetWatchdog terpasang dan berjalan. Log: ' (Join-Path $PSScriptRoot 'net-watchdog.log')

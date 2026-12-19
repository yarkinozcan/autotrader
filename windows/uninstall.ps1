# Removes autostart and the desktop icon, and stops the engine. Your data is kept.
Remove-Item (Join-Path ([Environment]::GetFolderPath('Startup')) 'Autotrader engine.lnk') -ErrorAction SilentlyContinue
Remove-Item (Join-Path ([Environment]::GetFolderPath('Desktop')) 'Autotrader.lnk') -ErrorAction SilentlyContinue
Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" |
  Where-Object { $_.CommandLine -like '*engine.ps1*' } |
  ForEach-Object { Invoke-CimMethod -InputObject $_ -MethodName Terminate | Out-Null }
Get-Process -Name autotrader -ErrorAction SilentlyContinue | Stop-Process -Force
Write-Host 'Autostart and desktop icon removed; engine stopped. Data in autotrader\data is kept.'

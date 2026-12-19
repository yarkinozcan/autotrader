# One-time setup: start at logon, desktop icon, and start the engine now.
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$ws = New-Object -ComObject WScript.Shell
$icon = Join-Path $root 'autotrader.ico'

# Stop an engine started the old way (start-live-paper.bat), so only the new one runs.
Get-Process -Name autotrader -ErrorAction SilentlyContinue | Stop-Process -Force

$startup = [Environment]::GetFolderPath('Startup')
$s = $ws.CreateShortcut((Join-Path $startup 'Autotrader engine.lnk'))
$s.TargetPath = Join-Path $env:WINDIR 'System32\wscript.exe'
$s.Arguments = '"' + (Join-Path $root 'engine-hidden.vbs') + '"'
$s.WorkingDirectory = $root
$s.IconLocation = $icon
$s.Description = 'Runs the Autotrader engine in the background'
$s.Save()

$desktop = [Environment]::GetFolderPath('Desktop')
$d = $ws.CreateShortcut((Join-Path $desktop 'Autotrader.lnk'))
$d.TargetPath = Join-Path $env:WINDIR 'System32\wscript.exe'
$d.Arguments = '"' + (Join-Path $root 'open-dashboard.vbs') + '"'
$d.WorkingDirectory = $root
$d.IconLocation = $icon
$d.Description = 'Autotrader dashboard'
$d.Save()

Start-Process -FilePath (Join-Path $env:WINDIR 'System32\wscript.exe') -ArgumentList ('"' + (Join-Path $root 'engine-hidden.vbs') + '"')
Write-Host ''
Write-Host 'Done.'
Write-Host ' - The engine now starts by itself when you log in to Windows.'
Write-Host ' - Open the dashboard with the Autotrader icon on your desktop.'
Write-Host ' - The first start builds the new version: give it a few minutes.'

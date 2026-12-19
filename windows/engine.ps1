# Autotrader engine supervisor. Started hidden at logon (see install.ps1).
# - Applies a new autotrader-new.zip (unpack + build) when one arrives.
# - Runs the engine and restarts it if it stops for any reason.
# - Only one copy runs at a time.
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$app  = Join-Path $root 'autotrader'
$logs = Join-Path $root 'logs'
New-Item -ItemType Directory -Force -Path $logs | Out-Null

$mutex = New-Object System.Threading.Mutex($false, 'Local\AutotraderEngineSupervisor')
if (-not $mutex.WaitOne(0)) { exit 0 }   # already running

$env:RUST_LOG = 'info'
$env:NO_COLOR = '1'

function Log([string]$msg) {
  $line = '{0}  {1}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $msg
  Add-Content -Path (Join-Path $logs 'supervisor.log') -Value $line
}

function Update-IfNeeded {
  $zip = Join-Path $root 'autotrader-new.zip'
  $marker = Join-Path $root '.applied-update'
  if (-not (Test-Path $zip)) { return }
  $stamp = (Get-Item $zip).LastWriteTimeUtc.Ticks.ToString()
  if ((Test-Path $marker) -and ((Get-Content $marker -Raw).Trim() -eq $stamp)) { return }
  $ulog = Join-Path $logs 'update.log'
  Log 'new version found: unpacking and building (a few minutes)'
  Set-Content -Path $ulog -Value ("update started " + (Get-Date))
  cmd /c "cd /d `"$root`" && tar -xf autotrader-new.zip >> `"$ulog`" 2>&1"
  cmd /c "cd /d `"$app`" && cargo build --release >> `"$ulog`" 2>&1"
  if ($LASTEXITCODE -eq 0) {
    Set-Content -Path $marker -Value $stamp
    Log 'update built'
  } else {
    Log 'update build FAILED (see logs\update.log); keeping the previous version'
  }
}

Log 'supervisor started'
while ($true) {
  Update-IfNeeded
  $exe = Join-Path $app 'target\release\autotrader.exe'
  if (-not (Test-Path $exe)) { Log 'engine not built yet; retrying in 60 s'; Start-Sleep 60; continue }
  $elog = Join-Path $logs ('engine-{0}.log' -f (Get-Date -Format 'yyyy-MM-dd'))
  Log 'starting engine'
  cmd /c "cd /d `"$app`" && `"$exe`" run -c config\live-paper.toml >> `"$elog`" 2>&1"
  Log ("engine stopped (exit code {0}); restarting in 15 s" -f $LASTEXITCODE)
  Start-Sleep 15
}

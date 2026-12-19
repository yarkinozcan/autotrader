@echo off
rem Restarts the engine now. It saves its state first; the launcher then applies autotrader-new.zip if it is new.
cd /d "%~dp0"
call :restart
echo Restarting. If there is a new version it is being built: the dashboard is back in a few minutes.
timeout /t 5 >nul
exit /b

:restart
tasklist /fi "imagename eq autotrader.exe" | find /i "autotrader.exe" >nul || exit /b
echo restart > "autotrader\data\live\RESTART"
for /l %%i in (1,1,30) do (
  timeout /t 1 >nul
  tasklist /fi "imagename eq autotrader.exe" | find /i "autotrader.exe" >nul || exit /b
)
rem An older engine that does not know the RESTART file: stop it the hard way.
taskkill /im autotrader.exe /f >nul 2>&1
del "autotrader\data\live\RESTART" >nul 2>&1
exit /b

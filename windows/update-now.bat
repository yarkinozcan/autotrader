@echo off
rem Restarts the engine now; the supervisor applies autotrader-new.zip first if it is new.
taskkill /im autotrader.exe /f >nul 2>&1
echo Restarting. If there is a new version it is being built: the dashboard is back in a few minutes.
timeout /t 5 >nul

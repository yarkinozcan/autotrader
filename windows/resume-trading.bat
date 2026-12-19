@echo off
rem Lifts "Stop trading" (the kill switch) and restarts the engine.
cd /d "%~dp0autotrader"
target\release\autotrader.exe resume --data-dir data\live
taskkill /im autotrader.exe /f >nul 2>&1
echo Trading resumes in about 15 seconds.
pause

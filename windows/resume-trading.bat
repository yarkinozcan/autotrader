@echo off
rem Lifts "Stop trading" (the kill switch) and restarts the engine so trading resumes.
cd /d "%~dp0"
autotrader\target\release\autotrader.exe resume --data-dir autotrader\data\live
call "%~dp0update-now.bat"
echo Trading resumes in about 20 seconds.
pause

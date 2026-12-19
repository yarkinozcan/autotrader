@echo off
rem Ends the app's Telegram session (it disappears from Telegram > Settings > Devices) and deletes it.
cd /d "%~dp0autotrader"
target\release\autotrader.exe telegram-logout -c config\live-paper.toml
call "%~dp0update-now.bat"
pause

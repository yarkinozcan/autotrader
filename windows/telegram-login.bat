@echo off
rem One-time Telegram login (your own account) so the app can read public channels.
rem First set TG_API_ID and TG_API_HASH from https://my.telegram.org (API development tools).
cd /d "%~dp0autotrader"
target\release\autotrader.exe telegram-login -c config\live-paper.toml
if %ERRORLEVEL%==0 call "%~dp0update-now.bat"
pause

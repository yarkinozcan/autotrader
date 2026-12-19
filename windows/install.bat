@echo off
rem One-time setup: start at logon + desktop icon. Safe to run again.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0install.ps1"
pause

@echo off
rem Ends game mode: the AI goes back to work and reads the news held while it was paused.
cd /d "%~dp0"
if exist autotrader\data\live\AI_PAUSED del autotrader\data\live\AI_PAUSED
echo Game mode OFF. The AI resumes within a few seconds and goes through the news it missed
echo (stories older than 6 hours are skipped: the market has already moved on).
timeout /t 6 >nul

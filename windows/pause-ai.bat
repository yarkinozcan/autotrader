@echo off
rem Game mode: pauses the local AI and frees the GPU within a few seconds.
rem Prices, waiting trades and news checking keep running. Undo with resume-ai.bat.
cd /d "%~dp0"
echo paused > autotrader\data\live\AI_PAUSED
echo Game mode ON. The AI model leaves the GPU in a few seconds
echo (if it is in the middle of reading a story, it finishes that first, up to a minute or two).
echo Approved and waiting trades still go through. Run resume-ai.bat when you are done.
timeout /t 6 >nul

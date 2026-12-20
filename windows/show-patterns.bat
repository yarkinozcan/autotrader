@echo off
rem How each Turkish market pattern held up against price history (also written to data\live\patterns-report.txt at every start).
cd /d "%~dp0autotrader"
target\release\autotrader.exe patterns -c config\live-paper.toml
pause

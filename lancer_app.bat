@echo off
cd /d "%~dp0"
if exist "target\release\notein-pdf.exe" (
    "target\release\notein-pdf.exe" %*
) else if exist ".venv\Scripts\python.exe" (
    ".venv\Scripts\python.exe" app.py %*
) else (
    python app.py %*
)
if errorlevel 1 pause

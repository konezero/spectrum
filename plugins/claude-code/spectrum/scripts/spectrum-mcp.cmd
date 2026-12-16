@echo off
rem Starts the Spectrum MCP server; input tools only when the person turned them on.
if exist "%~dp0..\bin\spectrum.exe" if exist "%~dp0..\bin\spectrum-canvas.exe" goto run
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%~dp0fetch.ps1" 1>&2 <nul
if errorlevel 1 exit /b 1
:run
if /i "%SPECTRUM_PLUGIN_INPUT%"=="true" goto input
"%~dp0..\bin\spectrum.exe" mcp
exit /b %errorlevel%
:input
"%~dp0..\bin\spectrum.exe" mcp --allow-input
exit /b %errorlevel%

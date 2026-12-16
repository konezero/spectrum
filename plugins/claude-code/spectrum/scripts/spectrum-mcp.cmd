@echo off
rem Starts the Spectrum MCP server from the verified programs.
rem Input tools only when the person turned them on; never with the argument no-input.
set "SPECTRUM_PLUGIN_BIN="
for /f "delims=" %%D in ('powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%~dp0fetch.ps1" ^<nul') do set "SPECTRUM_PLUGIN_BIN=%%D"
if not defined SPECTRUM_PLUGIN_BIN exit /b 1
set "SPECTRUM_PLUGIN_EXE=%~dp0..\bin\%SPECTRUM_PLUGIN_BIN%\spectrum.exe"
if /i "%~1"=="no-input" goto plain
if /i "%SPECTRUM_PLUGIN_INPUT%"=="true" goto input
:plain
"%SPECTRUM_PLUGIN_EXE%" mcp
exit /b %errorlevel%
:input
"%SPECTRUM_PLUGIN_EXE%" mcp --allow-input
exit /b %errorlevel%

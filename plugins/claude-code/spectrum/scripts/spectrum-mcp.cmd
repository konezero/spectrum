@echo off
rem Starts the bundled Spectrum MCP server; input tools only when the person turned them on.
if /i "%SPECTRUM_PLUGIN_INPUT%"=="true" goto input
"%~dp0..\bin\spectrum.exe" mcp
exit /b %errorlevel%
:input
"%~dp0..\bin\spectrum.exe" mcp --allow-input
exit /b %errorlevel%

@echo off
rem Installs the SCC Replay Channel source for OBS 28 and newer (tested target: OBS 32).
rem Close OBS first. No admin needed: it goes into OBS's shared plugin folder in ProgramData.
setlocal
set DEST=%ProgramData%\obs-studio\plugins\scc-replay-source\bin\64bit
if not exist "%DEST%" mkdir "%DEST%"
copy /Y "%~dp0scc-replay-source.dll" "%DEST%\" >nul
if errorlevel 1 (
  echo Could not copy the plugin. Is OBS still open?
  pause
  exit /b 1
)
echo SCC Replay Channel installed in %DEST%
echo Start OBS, then Sources ^> + ^> SCC Replay Channel.
pause

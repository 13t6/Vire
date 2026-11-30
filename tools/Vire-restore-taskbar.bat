@echo off
rem Rescue: if the Windows taskbar is missing after Vire was closed from outside (Task Manager "End task",
rem a crash, a power cut), double-click this. It gives the taskbar back. Then start Vire again if you want.
taskkill /f /im Vire.exe >nul 2>&1
"%~dp0Vire.exe" --restore-taskbar
echo Done. The Windows taskbar is back.
pause

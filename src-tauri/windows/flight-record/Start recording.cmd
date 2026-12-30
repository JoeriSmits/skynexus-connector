@echo off
title SkyNexus flight recording
echo Leave this window open during the whole flight.
echo It stops when MSFS closes, or press Ctrl+C.
echo The recording is written to this folder and stays on your computer.
echo.
"%~dp0skynexus-connector.exe" --flight-record "%~dp0."
echo.
pause

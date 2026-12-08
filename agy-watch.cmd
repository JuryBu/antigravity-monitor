@echo off
setlocal EnableExtensions
set "PYTHONUTF8="
set "PYTHONIOENCODING=utf-8"
set "APP_DIR=%~dp0"
set "RUST_CLI=%APP_DIR%bin\antigravity-monitor-cli.exe"
if "%~1"=="" if "%1"=="" goto no_args
if /i "%~1"=="--python" goto force_python
if /i "%~2"=="--python" goto force_python
if /i "%~3"=="--python" goto force_python
if /i "%~4"=="--python" goto force_python
if /i "%~5"=="--python" goto force_python
if /i "%~6"=="--python" goto force_python
if /i "%~7"=="--python" goto force_python
if /i "%~8"=="--python" goto force_python
if /i "%~9"=="--python" goto force_python
if exist "%RUST_CLI%" goto run_rust_raw
call :find_python
"%PY_EXE%" -B "%APP_DIR%main.py" %*
set "RESULT=%ERRORLEVEL%"
exit /b %RESULT%
:no_args
if exist "%RUST_CLI%" goto run_rust_default
call :find_python
"%PY_EXE%" -B "%APP_DIR%main.py" --cli --readonly
set "RESULT=%ERRORLEVEL%"
exit /b %RESULT%
:run_rust_default
"%RUST_CLI%" --cli --readonly
set "RESULT=%ERRORLEVEL%"
exit /b %RESULT%
:run_rust_raw
"%RUST_CLI%" %*
set "RESULT=%ERRORLEVEL%"
exit /b %RESULT%
:force_python
setlocal EnableExtensions EnableDelayedExpansion
set "PY_ARGS="
:strip_loop
if "%~1"=="" if "%1"=="" goto strip_done
if /i "%~1"=="--python" goto strip_next
if defined PY_ARGS set "PY_ARGS=!PY_ARGS! %1"
if not defined PY_ARGS set "PY_ARGS=%1"
:strip_next
shift
goto strip_loop
:strip_done
call :find_python
if not defined PY_ARGS goto run_py_default
"%PY_EXE%" -B "%APP_DIR%main.py" !PY_ARGS!
set "RESULT=%ERRORLEVEL%"
exit /b %RESULT%
:run_py_default
"%PY_EXE%" -B "%APP_DIR%main.py" --cli --readonly
set "RESULT=%ERRORLEVEL%"
exit /b %RESULT%
:find_python
set "PY_EXE="
for %%P in (
    "%APP_DIR%.venv\Scripts\python.exe"
    "%APP_DIR%venv\Scripts\python.exe"
    "%LOCALAPPDATA%\Programs\Python\Python314\python.exe"
    "%LOCALAPPDATA%\Programs\Python\Python313\python.exe"
    "%LOCALAPPDATA%\Programs\Python\Python312\python.exe"
    "%LOCALAPPDATA%\Programs\Python\Python311\python.exe"
    "%LOCALAPPDATA%\Programs\Python\Python310\python.exe"
    "%ProgramFiles%\Python314\python.exe"
    "%ProgramFiles%\Python313\python.exe"
    "%ProgramFiles%\Python312\python.exe"
    "%ProgramFiles%\Python311\python.exe"
    "%ProgramFiles%\Python310\python.exe"
) do (
    if not defined PY_EXE if exist "%%~P" set "PY_EXE=%%~P"
)
if not defined PY_EXE (
    for %%V in (3.14 3.13 3.12 3.11 3.10) do (
        if not defined PY_EXE (
            for /f "usebackq delims=" %%E in (`py -%%V -c "import sys; print(sys.executable)" 2^>nul`) do (
                if exist "%%~E" set "PY_EXE=%%~E"
            )
        )
    )
)
if not defined PY_EXE set "PY_EXE=python"
exit /b 0

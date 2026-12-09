Option Explicit
Dim fso, shell, appDir, rustGuiPath, pythonwPath, cmd
Dim forcePython, fwdArgs, i, arg
Set fso = CreateObject("Scripting.FileSystemObject")
Set shell = CreateObject("WScript.Shell")
appDir = fso.GetParentFolderName(WScript.ScriptFullName)
rustGuiPath = appDir & "\bin\antigravity-monitor.exe"

Function QuoteWinArg(s)
    Dim needQuote, k, ch, bsCount, out
    needQuote = (Len(s) = 0) Or (InStr(s, " ") > 0) Or (InStr(s, vbTab) > 0) Or (InStr(s, """") > 0)
    If Not needQuote Then
        QuoteWinArg = s
        Exit Function
    End If
    out = """"
    bsCount = 0
    For k = 1 To Len(s)
        ch = Mid(s, k, 1)
        If ch = "\" Then
            bsCount = bsCount + 1
        ElseIf ch = """" Then
            out = out & String(bsCount * 2 + 1, "\") & """"
            bsCount = 0
        Else
            If bsCount > 0 Then
                out = out & String(bsCount, "\")
                bsCount = 0
            End If
            out = out & ch
        End If
    Next
    If bsCount > 0 Then
        out = out & String(bsCount * 2, "\")
    End If
    QuoteWinArg = out & """"
End Function

forcePython = False
fwdArgs = ""
For i = 0 To WScript.Arguments.Count - 1
    arg = WScript.Arguments(i)
    If LCase(arg) = "--python" Then
        forcePython = True
    Else
        fwdArgs = fwdArgs & " " & QuoteWinArg(arg)
    End If
Next

Function FindPythonW()
    Dim localApp, progFiles, candidates, item
    localApp = shell.ExpandEnvironmentStrings("%LOCALAPPDATA%")
    progFiles = shell.ExpandEnvironmentStrings("%ProgramFiles%")
    candidates = Array( _
        appDir & "\.venv\Scripts\pythonw.exe", _
        appDir & "\venv\Scripts\pythonw.exe", _
        localApp & "\Programs\Python\Python314\pythonw.exe", _
        localApp & "\Programs\Python\Python313\pythonw.exe", _
        localApp & "\Programs\Python\Python312\pythonw.exe", _
        localApp & "\Programs\Python\Python311\pythonw.exe", _
        localApp & "\Programs\Python\Python310\pythonw.exe", _
        progFiles & "\Python314\pythonw.exe", _
        progFiles & "\Python313\pythonw.exe", _
        progFiles & "\Python312\pythonw.exe", _
        progFiles & "\Python311\pythonw.exe", _
        progFiles & "\Python310\pythonw.exe", _
        localApp & "\Programs\Python\Python39\pythonw.exe" _
    )
    For Each item In candidates
        If fso.FileExists(item) Then
            FindPythonW = """" & item & """"
            Exit Function
        End If
    Next
    FindPythonW = "pythonw.exe"
End Function

shell.CurrentDirectory = appDir
If (Not forcePython) And fso.FileExists(rustGuiPath) Then
    cmd = """" & rustGuiPath & """" & fwdArgs
    shell.Run cmd, 0, False
Else
    On Error Resume Next
    shell.Environment("Process")("PYTHONUTF8") = ""
    On Error GoTo 0
    pythonwPath = FindPythonW()
    cmd = pythonwPath & " """ & appDir & "\main.py""" & fwdArgs
    shell.Run cmd, 0, False
End If

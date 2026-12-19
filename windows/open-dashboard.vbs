' Desktop icon: makes sure the engine is running, then opens the dashboard in its own window.
Set sh = CreateObject("WScript.Shell")
dir = CreateObject("Scripting.FileSystemObject").GetParentFolderName(WScript.ScriptFullName)
sh.Run "wscript.exe """ & dir & "\engine-hidden.vbs""", 0, False
sh.Run "cmd /c start """" msedge --app=http://127.0.0.1:9184/ --window-size=1440,900", 0, False

on run argv
  set lineText to "cd ~ &&"
  repeat with arg in argv
    set lineText to lineText & " " & quoted form of (contents of arg)
  end repeat
  tell application "Terminal"
    activate
    do script lineText
  end tell
end run

#!/bin/bash
# Shows the icon with its menu open, for a look at a screenshot.
"$1" icon &
sleep 8
osascript -e 'tell application "System Events" to tell process "ar9271" to click menu bar item 1 of menu bar 2' &
sleep 4
screencapture -x icon.png
kill %1

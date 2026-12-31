#!/bin/bash
# Shows the icon with its menu open, and writes a screenshot to the log.
"$1" icon &
sleep 8
osascript -e 'tell application "System Events" to tell process "ar9271"
  set bar to menu bar (count of menu bars)
  ignoring application responses
    click menu bar item (count of menu bar items of bar) of bar
  end ignoring
end tell'
sleep 3
screencapture -x icon.png
wide=$(sips -g pixelWidth icon.png | awk '/pixelWidth/ { print $2 }')
sips --cropToHeightWidth 420 900 --cropOffset 0 $((wide - 900)) icon.png > /dev/null
sips -s format jpeg -s formatOptions 60 -Z 900 icon.png --out icon.jpg > /dev/null
echo "IMAGE $(base64 -i icon.jpg | tr -d '\n')"
kill %1

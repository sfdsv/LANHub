#!/bin/sh
# Login, SendTo and desktop actions pass exactly the original arguments.
exec /usr/bin/lanhub --tray "$@"

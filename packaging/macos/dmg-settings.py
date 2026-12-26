# dmgbuild settings for the Scryer Transcode disk image.
#
# dmgbuild runs this file without `__file__`, so every path arrives as a `-D`
# define from build-dmg.sh.
import os

app_path = defines["app"]  # noqa: F821 - injected by dmgbuild
assets = defines["assets"]  # noqa: F821 - injected by dmgbuild
app_name = os.path.basename(app_path)

# Compressed and read-only.
format = "UDZO"  # noqa: A001 - dmgbuild reads this name

files = [app_path]
symlinks = {"Applications": "/Applications"}

icon = os.path.join(assets, "scryer-transcode.icns")
background = os.path.join(assets, "dmg-background.tiff")

window_rect = ((200, 120), (600, 400))
default_view = "icon-view"
show_status_bar = False
show_tab_view = False
show_toolbar = False
show_pathbar = False
show_sidebar = False

icon_size = 128
text_size = 12

# The background's arrow runs between these two icon centres; they move together.
icon_locations = {
    app_name: (140, 210),
    "Applications": (460, 210),
}

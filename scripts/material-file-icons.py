"""Bundle VS Code Material Icon Theme file icons. Run from the repository root
with the unpacked npm package directory as the argument (npm pack material-icon-theme@5.41.0).
"""
import json
from pathlib import Path
import shutil
import sys

package = Path(sys.argv[1])
output = Path("crates/app/assets/material-file-icons")
output.mkdir(exist_ok=True)
manifest = json.loads((package / "dist/material-icons.json").read_text())
icons = {manifest["file"]}
bundle = {}
for group in ("fileNames", "fileExtensions"):
    entries = {}
    for key, dark in manifest[group].items():
        light = manifest["light"][group].get(key, dark)
        entries[key.lower()] = [dark, light]
        icons.update((dark, light))
    bundle[group] = entries

bundle["icons"] = {
    key: (package / "dist" / manifest["iconDefinitions"][key]["iconPath"]).read_text()
    for key in sorted(icons)
}
(output / "theme.json").write_text(json.dumps(bundle, indent=2, sort_keys=True) + "\n")
shutil.copyfile(package / "LICENSE", output / "LICENSE")

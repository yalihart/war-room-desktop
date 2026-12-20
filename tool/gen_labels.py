import re
import pathlib

root = pathlib.Path(__file__).resolve().parents[1]
slint = (root / "crates" / "warroom" / "ui" / "app.slint").read_text(encoding="utf-8")
block = slint.split("export global L {", 1)[1].split("}", 1)[0]
props = re.findall(r"in-out property <string> ([A-Za-z0-9_-]+)", block)
lines = [
    "use slint::ComponentHandle;",
    "use warroom_core::{tr, Lang};",
    "",
    "use crate::AppWindow;",
    "",
    "pub fn apply_labels(ui: &AppWindow, lang: Lang) {",
    "    let l = ui.global::<crate::L>();",
]
# Slint treats "-" and "_" alike in names, so match each property to the real key.
i18n = (root / "crates" / "warroom-core" / "src" / "i18n.rs").read_text(encoding="utf-8")
catalog = re.findall(r'^\s+\("([A-Za-z0-9_.]+)",', i18n, re.M)
norm = lambda k: re.sub(r"[._-]", "-", k)
by_norm = {norm(k): k for k in catalog}
for prop in props:
    key = by_norm.get(norm(prop)) or prop.replace("-", ".", 1)
    setter = "set_" + prop.replace("-", "_")
    lines.append(f'    l.{setter}(tr(lang, "{key}").into());')
lines.append("}")
lines.append("")
out = root / "crates" / "warroom" / "src" / "labels.rs"
out.write_text("\n".join(lines), encoding="utf-8")
print(len(props), "labels")

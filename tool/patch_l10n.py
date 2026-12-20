import re
import pathlib

path = pathlib.Path(__file__).resolve().parents[1] / "crates" / "warroom" / "ui" / "app.slint"
text = path.read_text(encoding="utf-8")
keys = sorted(set(re.findall(r'translate\("([^"]+)"\)', text)))
print("keys", len(keys))

def prop(key: str) -> str:
    return key.replace(".", "-")

# Simple call sites: lang-rev >= 0 ? translate("key") : ""
def repl_simple(m: re.Match) -> str:
    return "L." + prop(m.group(1))

text2 = re.sub(
    r'lang-rev >= 0 \? translate\("([^"]+)"\) : ""',
    repl_simple,
    text,
)

# Remaining translate( calls
left = re.findall(r'translate\([^)]*\)', text2)
print("remaining", left)

props = "\n".join(
    f'    in-out property <string> {prop(k)}: "";' for k in keys
)
global_block = "export global L {\n" + props + "\n}\n\n"
marker = "export struct Row {"
if marker not in text2:
    raise SystemExit("marker missing")
text2 = text2.replace(marker, global_block + marker, 1)
path.write_text(text2, encoding="utf-8")
print("wrote", path)

"""Compile the shipped PE admission function with a one-entry mock DXVK FIFO."""
from pathlib import Path
import hashlib
import os
import subprocess
import tempfile

component = Path(__file__).resolve().parents[1]
source = (component / "src/pe_graphics_relay.rs").read_text()
start = source.index("unsafe fn ordered_batch(")
end = source.index("\nunsafe fn record_path(", start)
body = source[start:end]
with tempfile.TemporaryDirectory(prefix="ordered-cap-") as scratch:
    folder = Path(scratch)
    fixture = folder / "fixture.rs"
    model = Path(__file__).with_suffix(".rs").read_text()
    fixture.write_text(model + "\n" + body)
    runner = folder / "fixture"
    subprocess.run([os.environ.get("RUSTC", "rustc"), "--edition=2021", "-D", "warnings",
                    str(fixture), "-o", str(runner)], check=True)
    subprocess.run([str(runner)], check=True)
    print("shipped ordered_batch SHA256", hashlib.sha256(body.encode()).hexdigest())

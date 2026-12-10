#!/usr/bin/env python3
"""Run the fixed bounded models; fail closed on invariant/tool failures."""
import os
from pathlib import Path
import subprocess
import sys
jar = Path(os.environ.get('TLA2TOOLS_JAR', '')).expanduser()
if not jar.is_file():
    sys.exit('Set TLA2TOOLS_JAR to an existing TLA+ tools jar')
root = Path(__file__).resolve().parent
for folder, name in [('commit','Commit'), ('checkpoint','Checkpoint'), ('bwtree','Directory')]:
    proc = subprocess.run(['java','-cp',str(jar.resolve()),'tlc2.TLC','-workers','1','-cleanup','-config',name+'.cfg',name+'.tla'], cwd=root/folder, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    (root/folder/'verification.txt').write_text(proc.stdout, encoding='utf-8')
    print(f'{folder}: exit {proc.returncode}')
    print('\n'.join(proc.stdout.splitlines()[-9:]))
    if proc.returncode or 'Model checking completed. No error has been found.' not in proc.stdout:
        sys.exit(proc.returncode or 1)

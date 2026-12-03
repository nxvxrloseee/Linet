#!/usr/bin/env python3
import importlib.util
from pathlib import Path
import subprocess
import tempfile

spec = importlib.util.spec_from_file_location('setup', Path(__file__).with_name('setup-ryoku.py'))
setup = importlib.util.module_from_spec(spec)
spec.loader.exec_module(setup)

with tempfile.TemporaryDirectory() as temp:
    user = Path(temp) / 'hypr/user.lua'
    setup.install_override(user)
    first = user.read_text()
    setup.install_override(user)
    assert user.read_text() == first
    for text in ['-- LINET RYOKU BEGIN', '-- LINET RYOKU END',
                 '-- LINET RYOKU END\n-- LINET RYOKU BEGIN',
                 '-- LINET RYOKU BEGIN\n-- LINET RYOKU BEGIN\n-- LINET RYOKU END']:
        user.write_text(text)
        try:
            setup.install_override(user)
        except ValueError:
            pass
        else:
            raise AssertionError('malformed markers accepted')
        assert user.read_text() == text
    user.write_text('this is not valid lua !!!')
    try:
        setup.install_override(user)
    except subprocess.CalledProcessError:
        pass
    else:
        raise AssertionError('invalid Lua accepted')
    assert user.read_text() == 'this is not valid lua !!!'
    assert list(user.parent.iterdir()) == [user]
print('Setup: missing file, idempotency, invalid markers and atomic validation OK')

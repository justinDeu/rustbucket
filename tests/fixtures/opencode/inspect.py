#!/usr/bin/env python3
"""Exercise the exact config with rustbucket ui-inspect; synthetic events, no daemon/model.
RB_UI_INSPECT_BINARY must name a build of this branch. Optional output directory
receives only synthetic frame captures (never live transcripts).
"""
import json
import os
from pathlib import Path
import selectors
import re
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parent
BIN = os.environ['RB_UI_INSPECT_BINARY']
SIZES = ((59, 26), (80, 24), (120, 40), (121, 40), (160, 50))
frames = {}
with tempfile.TemporaryDirectory(prefix='rb-opencode-inspect-') as data:
    env = dict(os.environ, RUSTBUCKET_DATA_DIR=data, RUSTBUCKET_CONFIG_DIR=str(ROOT), TMPDIR=data)
    p = subprocess.Popen([BIN, 'ui-inspect', '--config-dir', str(ROOT), '--width', '120', '--height', '40'],
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
    token = None
    try:
        def ask(label, op='frame', **kw):
            global token
            req = dict(op=op, **kw)
            if op != 'frame':
                req['expected'] = token.copy()
            p.stdin.write(json.dumps(req) + '\n')
            p.stdin.flush()
            with selectors.DefaultSelector() as selector:
                selector.register(p.stdout, selectors.EVENT_READ)
                assert selector.select(15), label + ' timed out'
            reply = json.loads(p.stdout.readline())
            assert reply['ok'], (label, reply)
            f = reply.get('frame')
            if f:
                token = {k: f[k] for k in ('instance_id', 'frame_id', 'action_id')}
                w = f['width']
                f['rows'] = [''.join(c['symbol'] for c in f['cells'][i:i+w]).rstrip()
                             for i in range(0, len(f['cells']), w)]
                assert f['diagnostics'] in ([], ['[]']), (label, f['diagnostics'])
                frames[label] = f
            if os.environ.get('RB_INSPECT_FAIL_AFTER') == label:
                raise AssertionError('injected cleanup-path failure: ' + label)
            return f

        def key(label, key, **kw):
            return ask(label, 'key', key=key, **kw)

        def leader(label, suffix):
            key(label + '-prefix', 'x', ctrl=True)
            return key(label, suffix)

        def text(f):
            return '\n'.join(f['rows'])

        def regions(f):
            return {r['id']: r for r in f['regions']}

        ask('bootstrap')
        ask('attached', 'event', event={'AttachAccepted': {
            'session_id': 'fixture-only', 'permission_mode': 'regular',
            'transcript': [], 'is_input_owner': True}})
        assert 'rustbucket' in text(ask('home'))
        assert not any(x in text(frames['home']) for x in ('$0', 'Big Pickle', 'Build ·'))
        ask('identity', 'event', event={'StatusChanged': {'status': {
            'provider': 'fixture', 'model': 'reported-model', 'mode': 'regular',
            'cwd': '/fixture/project', 'session_cost': 0.125,
            'context': {'used': 42000, 'window': 100000, 'percent': 42}}}})
        for width, height in SIZES:
            f = ask(f'idle-{width}', 'resize', width=width, height=height)
            r = regions(f)
            assert r['input']['width'] == min(75, width - 4)
            assert r['input']['x'] == (width - r['input']['width']) // 2
            assert r['input']['height'] == 3
            assert r['statusline']['y'] == r['input']['y'] + 3
            assert f['cursor']['y'] == r['input']['y'] + 1
            assert f['cursor']['x'] == r['input']['x'] + 3
            assert 'opencode_sidebar' not in r
            assert 'regular' in text(f)
            cell = f['cells'][(r['input']['y'] + 1) * width + r['input']['x'] + 4]
            assert cell['bg'] == 'Rgb(20, 20, 20)', cell
        ask('wide', 'resize', width=120, height=40)
        f = key('mode-request', 'tab')
        assert 'regular' in text(f), 'mode must not change before daemon acknowledgment'
        f = ask('mode-ack', 'event', event={'PermissionModeChanged': {
            'mode':'build','session_id':'fixture-only'}})
        assert 'build' in text(f)
        f = key('mode-reverse-request', 'backtab', shift=True)
        assert 'build' in text(f)
        ask('mode-restore', 'event', event={'PermissionModeChanged': {
            'mode':'regular','session_id':'fixture-only'}})
        f = leader('sidebar-open', 'b')
        assert 'Context' in text(f) and '42% used' in text(f), text(f)
        assert '$0.1250 spent' in text(f)
        for width, height in SIZES:
            f = ask(f'sidebar-overlay-{width}', 'resize', width=width, height=height)
            assert any(r['kind'] == 'window' and r['id'] == 'opencode_sidebar_float' and
                       r['width'] == 42 and r['x'] == width - 42
                       for r in f['regions']), f['regions']
        key('sidebar-close', 'esc')
        ask('wide-again', 'resize', width=120, height=40)
        f = leader('themes', 't')
        assert 'Themes' in text(f), text(f)
        key('theme-close', 'esc')
        f = key('palette', 'p', ctrl=True)
        assert 'command' in text(f).lower(), text(f)
        for width, height in SIZES:
            f = ask(f'palette-{width}', 'resize', width=width, height=height)
            assert 'command' in text(f).lower()
        ask('palette-width', 'resize', width=120, height=40)
        key('chord-prefix', 'x', ctrl=True)
        key('chord-suffix', 'b')
        assert 'opencode_sidebar' not in regions(ask('chord-isolation'))
        key('palette-close', 'esc')
        ask('slash', 'paste', text='/')
        key('slash-clear', 'backspace')
        ask('draft', 'paste', text='fixture draft')
        key('newline', 'j', ctrl=True)
        f = ask('second-line', 'paste', text='second line')
        assert regions(f)['input']['height'] == 4
        for width, height in SIZES:
            f = ask(f'draft-{width}', 'resize', width=width, height=height)
            assert 'fixture draft' in text(f) and 'second line' in text(f)
            assert f['cursor'] is not None
        ask('unicode', 'paste', text=' 界e\u0301')
        for width, height in SIZES:
            f = ask(f'unicode-{width}', 'resize', width=width, height=height)
            assert f['cursor'] is not None
            assert any(c['symbol'] == '界' for c in f['cells'])
            assert any(c['symbol'] == 'e\u0301' for c in f['cells'])
        ask('draft-width', 'resize', width=120, height=40)
        f = key('search', 'f', ctrl=True)
        assert f['state']['mode'] == 'search'
        key('search-close', 'esc')
        # Replace the synthetic session, not the native transcript renderer.
        transcript = [dict(id='u', role='User', created_at=1, content=[{'type':'text','text':'Inspect the fixture'}]),
                      dict(id='a', role='Assistant', created_at=1, content=[{'type':'text','text':'A **synthetic** response.'},
                           {'type':'tool_use','id':'t','name':'shell','input':{'command':'printf fixture'}}])]
        ask('tools', 'event', event={'AttachAccepted': {'session_id':'fixture-only',
            'permission_mode':'regular','transcript':transcript,'is_input_owner':True}})
        for width, height in SIZES:
            f = ask(f'session-{width}', 'resize', width=width, height=height)
            r = regions(f)
            assert ('opencode_sidebar' in r) == (width > 120)
            assert r['input']['width'] == width - 4 - (42 if width > 120 else 0)
            if width > 120:
                assert r['opencode_sidebar']['width'] == 42
                hidden = leader(f'sidebar-hide-{width}', 'b')
                assert 'opencode_sidebar' not in regions(hidden)
                assert regions(hidden)['input']['width'] == width - 4
                f = leader(f'sidebar-restore-{width}', 'b')
                assert regions(f)['opencode_sidebar']['width'] == 42
            assert 'Inspect the fixture' in text(f)
            user_y = next(i for i, row in enumerate(f['rows']) if 'Inspect the fixture' in row)
            assert '┃  Inspect the fixture' in f['rows'][user_y]
            assert any(c['bg'] == 'Rgb(20, 20, 20)' for c in
                       f['cells'][user_y * width:(user_y + 1) * width])
            assert '● A synthetic' not in text(f)
        ask('session-width', 'resize', width=120, height=40)
        approval = {'BatchApprovalRequested': {'session_id':'fixture-only','held_allow':[], 'items':[
            {'approval_id':'approval-1','tool_name':'shell','args':{'command':'printf fixture'},
             'reason':'Synthetic permission review','mode':'regular','matched_rules':['fixture.ask']}]}}
        f = ask('approval', 'event', event=approval)
        assert f['state']['mode'] == 'approval' and 'printf fixture' in text(f)
        assert 'statusline' not in regions(f)
        # Leader must not open a layout while the approval owns input.
        leader('approval-leader', 'b')
        assert 'opencode_sidebar' not in regions(ask('approval-isolation'))
        for width, height in (*SIZES, (19,8)):
            f = ask(f'approval-{width}', 'resize', width=width, height=height)
            assert f['state']['mode'] == 'approval'
            if width >= 59:
                assert any(all(label in row for label in ('Once', 'Session', 'Project', 'Reject'))
                           for row in f['rows']), text(f)
                assert 'saved for this project' in text(f)
        f = key('tiny-accept-refused', 'y')
        assert f['state']['mode'] == 'approval'
        key('tiny-deny', 'n')
        ask('resolved', 'event', event={'BatchApprovalResolved': {'session_id':'fixture-only','approval_ids':['approval-1']}})
        ask('review-space', 'resize', width=120, height=40)
        ask('approval-again', 'event', event=approval)
        f = key('accept-visible', 'y')
        assert f['state']['mode'] != 'approval'
        ask('stream-reset', 'event', event={'AttachAccepted': {'session_id':'fixture-only',
            'permission_mode':'regular','transcript':[],'is_input_owner':True}})
        ask('stream-start', 'event', event='AssistantMessageStart')
        ask('stream-text', 'event', event={'AssistantTextDelta': {'text':'Before the tool.'}})
        ask('stream-tool', 'event', event={'AssistantToolUseStart': {'id':'read-stream','name':'read_file'}})
        ask('stream-args', 'event', event={'AssistantToolUseDelta': {
            'id':'read-stream','partial_json':'{"path":"fixture.txt"}'}})
        ask('stream-stop', 'event', event={'AssistantToolUseStop': {'id':'read-stream'}})
        ask('stream-tail', 'event', event={'AssistantTextDelta': {'text':'After the tool.'}})
        for width, height in SIZES:
            f = ask(f'streaming-{width}', 'resize', width=width, height=height)
            assert 'opencode_home' not in regions(f)
            assert 'Before the tool.' in text(f) and 'After the tool.' in text(f)
            assert 'fixture.txt' in text(f), text(f)
            assert text(f).index('Before the tool.') < text(f).index('fixture.txt') < text(f).index('After the tool.')
            assert ('opencode_sidebar' in regions(f)) == (width > 120)
        ask('stream-finished', 'event', event={'AssistantMessageFinished': {'message': {
            'id':'stream-finished','role':'Assistant','created_at':1,
            'content':[{'type':'text','text':'Before the tool. After the tool.'}]}}})
        tools = []
        for i, name, args, output, error in (
            ('read', 'read_file', {'path':'fixture.txt'}, 'READ_CONTENT', False),
            ('glob', 'glob', {'path':'src','pattern':'**/*.rs'}, 'src/main.rs', False),
            ('error', 'read_file', {'path':'missing.txt'}, 'Permission denied fixture', True),
        ):
            tools.append(dict(id='call-'+i, role='Assistant', created_at=1, content=[
                {'type':'tool_use','id':i,'name':name,'input':args}]))
            tools.append(dict(id='result-'+i, role='User', created_at=1, content=[
                {'type':'tool_result','tool_use_id':i,'tool_name':name,'output':output,'is_error':error}]))
        ask('tool-results', 'event', event={'AttachAccepted': {'session_id':'fixture-only',
            'permission_mode':'regular','transcript':tools,'is_input_owner':True}})
        f = ask('tool-results-size', 'resize', width=120, height=40)
        assert '✓ Read fixture.txt' in text(f)
        assert 'Glob **/*.rs in src' in text(f)
        assert 'Permission denied fixture' in text(f)
        assert 'READ_CONTENT' not in text(f)
        key('tool-navigation', 'esc')
        key('tool-expand-prefix', 'z')
        f = key('tool-expand', 'r', shift=True)
        assert 'READ_CONTENT' in text(f), (f['state'], text(f))
        key('tool-collapse-prefix', 'z')
        f = key('tool-collapse', 'm', shift=True)
        assert 'READ_CONTENT' not in text(f)
        assert '✓ Read fixture.txt' in text(f)
        key('back-to-editor', 'i')
        question = {'Question': {'question': {'id':'question-1','session_id':'fixture-only','kind':'plugin',
            'title':'Choose implementation','body':'Select an implementation approach.',
            'options':[{'id':'simple','label':'Simple change'},{'id':'reject','label':'Reject'}],
            'default':'reject'}}}
        ask('question', 'event', event=question)
        for width, height in SIZES:
            f = ask(f'question-{width}', 'resize', width=width, height=height)
            assert 'Choose implementation' in text(f) and 'Simple change' in text(f)
        time.sleep(0.45)  # native question anti-stray-key quiet window
        key('question-reject', 'esc')
        ask('question-closed', 'event', event={'QuestionClosed': {'id':'question-1'}})
        plan = {'BatchApprovalRequested': {'session_id':'fixture-only','held_allow':[], 'items':[
            {'approval_id':'plan-1','tool_name':'exit_plan','args':{'plan':'1. Verify the fixture'},
             'reason':'Review the proposed plan','mode':'plan','editable':'plan',
             'choices':[{'choice':'plan_regular','label':'Implement with approvals'},
                        {'choice':'plan_keep','label':'Keep planning'}]}]}}
        ask('plan', 'event', event=plan)
        for width, height in SIZES:
            f = ask(f'plan-{width}', 'resize', width=width, height=height)
            assert 'Verify the fixture' in text(f) and 'Implement with approvals' in text(f)
            assert f['state']['mode'] == 'approval'
        key('plan-reject', 'n')
        ask('plan-resolved', 'event', event={'BatchApprovalResolved': {
            'session_id':'fixture-only','approval_ids':['plan-1']}})
        ask('close', 'close')
        p.wait(timeout=10)
        assert p.returncode == 0, p.stderr.read()
    finally:
        if p.poll() is None:
            p.stdin.close()
            try:
                p.wait(timeout=3)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()
assert not Path(data).exists(), 'fixture process scratch must be owned by the Python temp guard'
if os.environ.get('RB_INSPECT_OUTPUT'):
    Path(os.environ['RB_INSPECT_OUTPUT']).write_text(json.dumps(frames, indent=2))
if os.environ.get('RB_INSPECT_CAPTURE_DIR'):
    directory = Path(os.environ['RB_INSPECT_CAPTURE_DIR'])
    directory.mkdir(parents=True, exist_ok=True)
    for name, frame in frames.items():
        (directory / (name + '.txt')).write_text('\n'.join(frame['rows']) + '\n')
        ansi = ['\x1b[2J']
        for i, cell in enumerate(frame['cells']):
            if cell['skip']:
                continue
            ansi.append(f'\x1b[{i // frame["width"] + 1};{i % frame["width"] + 1}H\x1b[0m')
            for field, code in (('fg', 38), ('bg', 48)):
                rgb = re.fullmatch(r'Rgb\((\d+), (\d+), (\d+)\)', cell[field])
                if rgb:
                    ansi.append(f'\x1b[{code};2;' + ';'.join(rgb.groups()) + 'm')
            ansi.append(cell['symbol'])
        ansi.append('\x1b[0m')
        (directory / (name + '.ansi')).write_text(''.join(ansi))
print(f'{len(frames)} synthetic OpenCode-config frames passed')

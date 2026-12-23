#!/usr/bin/env python3
"""Generate crates/config/src/schema_sections.rs from upstream DEFAULT_CONFIG.

Usage: python3 -I scripts/config_schema/generate.py [--upstream DIR] [--check]
Stdlib only. Upstream is parsed with `ast` and never imported or executed;
non-literal expressions (calls, names) become null defaults.
--check exits 1 if the committed file differs from the generated output.
"""
import ast, json, re, os, sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
args = sys.argv[1:]
CHECK = '--check' in args
upstream = os.path.expanduser('~/tmp/hermes-agent-upstream')
if '--upstream' in args:
    upstream = args[args.index('--upstream') + 1]

class Unsupported(Exception):
    pass

NAMES = {}

def ev(n):
    if isinstance(n, ast.Name) and n.id in NAMES:
        return NAMES[n.id]
    if isinstance(n, ast.JoinedStr):
        raise Unsupported
    if isinstance(n, ast.Constant):
        return n.value
    if isinstance(n, ast.Dict):
        out = {}
        for k, v in zip(n.keys, n.values):
            if k is None:
                out.update(ev(v))
            else:
                out[ev(k)] = ev(v)
        return out
    if isinstance(n, ast.Call) and isinstance(n.func, ast.Name) and n.func.id == '_aux':
        # Mirror of hermes_cli/config_defaults_auxiliary.py::_aux (pure data factory).
        kw = {k.arg: ev(k.value) for k in n.keywords}
        block = {"provider": "auto", "model": "", "base_url": "", "api_key": "",
                 "timeout": ev(n.args[0]), "extra_body": {}}
        if kw.pop('reasoning_effort', True) is not False:
            block["reasoning_effort"] = ""
        block.update(kw)
        return block
    if isinstance(n, (ast.List, ast.Tuple)):
        return [ev(e) for e in n.elts]
    if isinstance(n, ast.UnaryOp) and isinstance(n.op, ast.USub):
        return -ev(n.operand)
    if isinstance(n, ast.BinOp):
        a, b = ev(n.left), ev(n.right)
        if isinstance(n.op, ast.Mult): return a * b
        if isinstance(n.op, ast.Add): return a + b
        if isinstance(n.op, ast.Sub): return a - b
    raise Unsupported

def ev_safe(n):
    try:
        return ev(n)
    except Unsupported:
        if isinstance(n, ast.Dict):
            return {ev(k): ev_safe(v) for k, v in zip(n.keys, n.values) if k is not None}
        if isinstance(n, (ast.List, ast.Tuple)):
            return [ev_safe(e) for e in n.elts]
        return None

tree = ast.parse(open(os.path.join(upstream, 'hermes_cli/config_defaults.py')).read())
def load_names(module_tree):
    for node in module_tree.body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name):
            try:
                NAMES[node.targets[0].id] = ev(node.value)
            except Unsupported:
                pass

# Pure-data sibling modules (config_defaults_*.py) are parsed, never imported.
for node in tree.body:
    if isinstance(node, ast.ImportFrom) and node.module and node.module.startswith('hermes_cli.config_defaults_'):
        sibling = os.path.join(upstream, node.module.replace('.', '/') + '.py')
        load_names(ast.parse(open(sibling).read()))

d = None
for node in tree.body:
    if isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name):
        try:
            NAMES[node.targets[0].id] = ev(node.value)
        except Unsupported:
            pass
    tg = node.targets[0] if isinstance(node, ast.Assign) else getattr(node, 'target', None)
    if getattr(tg, 'id', '') == 'DEFAULT_CONFIG' and node.value is not None:
        d = ev_safe(node.value)
assert isinstance(d, dict), 'DEFAULT_CONFIG not found'

KEYWORDS = {'type','match','move','ref','use','loop','async','await','fn','mod','self','super','where','in','as','box','do','final','try','yield','macro','override','priv','typeof','unsized','virtual','abstract','become'}
NULLABLE = {
    'max_concurrent_sessions': 'Option<i64>', 'database.wal_autocheckpoint': 'Option<i64>',
    'database.journal_size_limit': 'Option<i64>', 'agent.max_turns': 'Option<i64>',
    'agent.budget_warning_ratio': 'Option<f64>', 'agent.run_budget_seconds': 'Option<i64>',
    'context_file_max_chars': 'Option<i64>', 'compression.threshold_tokens': 'Option<i64>',
    'compression.codex_responses_compact_threshold': 'Option<i64>',
    'cron.max_parallel_jobs': 'Option<i64>', 'vision.max_calls_per_image': 'Option<i64>',
    'kanban.max_in_progress': 'Option<i64>', 'kanban.max_in_progress_per_profile': 'Option<i64>',
}
# keys only present in cli-config.yaml.example / legacy layouts (path -> (type, default))
EXTRA = {
    '': [
        ('platform_toolsets', 'Value', 'Value::Null'), ('mcp_servers', 'Value', 'Value::Null'),
        ('model_aliases', 'Value', 'Value::Null'), ('platforms', 'Value', 'Value::Null'),
        ('provider_routing', 'Value', 'Value::Null'), ('image_gen', 'Value', 'Value::Null'),
        ('timeouts', 'Value', 'Value::Null'), ('tool_budget', 'Value', 'Value::Null'),
        ('group_sessions_per_user', 'bool', 'true'), ('worktree', 'bool', 'true'),
        ('worktree_sync', 'bool', 'true'), ('container_cpu', 'i64', '1'),
        ('container_memory', 'i64', '5120'), ('container_disk', 'i64', '51200'),
        ('container_persistent', 'bool', 'true'),
    ],
    'agent': [('personalities', 'Value', 'Value::Null'), ('reasoning_effort', 'String', '"medium".to_owned()')],
    'code_execution': [('max_tool_calls', 'i64', '50'), ('timeout', 'Value', 'Value::Null')],
    'database': [('synchronous', 'String', '"FULL".to_owned()')],
    'display': [('busy_ack_detail', 'bool', 'true'), ('cleanup_progress', 'bool', 'false'),
                ('long_running_notifications', 'bool', 'true'), ('tool_progress', 'String', '"off".to_owned()')],
    'skills': [('creation_nudge_interval', 'i64', '15')],
    'stt': [('prompt', 'String', '"Hermes, Teknium, Nous Research, kanban".to_owned()'),
            ('provider', 'String', '"local".to_owned()'), ('providers', 'Value', 'Value::Null')],
    'terminal': [('lifetime_seconds', 'i64', '300')],
}
HAND = {'model': ('ModelSection', 'ModelSection::default()')}

def ident(k):
    if not re.fullmatch(r'[A-Za-z_][A-Za-z0-9_]*', k): return None
    return 'r#'+k if k in KEYWORDS else k

def rs_str(s): return "".join(c if ord(c)<128 else "\\u{%x}" % ord(c) for c in json.dumps(s, ensure_ascii=False))
def fl(x):
    r = repr(float(x))
    return r if ('.' in r or 'e' in r) else r+'.0'

def leaf(path, v):
    if path in NULLABLE: return NULLABLE[path], 'None'
    if isinstance(v, bool): return 'bool', 'true' if v else 'false'
    if isinstance(v, int): return 'i64', str(v)
    if isinstance(v, float): return 'f64', fl(v)
    if isinstance(v, str): return 'String', rs_str(v)+'.to_owned()'
    if isinstance(v, list) and all(isinstance(i, str) for i in v):
        if not v: return 'Vec<String>', 'Vec::new()'
        return 'Vec<String>', 'vec!['+', '.join(rs_str(i)+'.to_owned()' for i in v)+']'
    return 'Value', 'Value::Null'

out = []
keys = []
def camel(path):
    return ''.join(p.capitalize() for p in re.split(r'[._]', path)) + 'Config' if path else 'Config'

def emit(path, obj):
    fields = []
    for k, v in obj.items():
        full = f'{path}.{k}' if path else k
        name = ident(k)
        if name is None:
            continue
        if full in HAND:
            ty, df = HAND[full]; keys.append(full)
        elif isinstance(v, dict) and v and all(ident(kk) for kk in v) and full not in ('moa.presets',) and not any(isinstance(x, dict) and False for x in v.values()):
            emit(full, v)
            ty = camel(full); df = ty+'::default()'
        elif isinstance(v, dict):
            ty, df = 'Value', 'Value::Null'; keys.append(full)
        else:
            ty, df = leaf(full, v); keys.append(full)
        fields.append((name, ty, df))
    have = {n for n, _, _ in fields}
    if path.startswith('auxiliary.') and 'provider' in obj:
        for n in ('region', 'deployment', 'deployment_name', 'api_version', 'azure_api_version',
                  'auth_mode', 'credentials', 'credentials_path', 'credentials_file',
                  'profile', 'aws_profile', 'project_id', 'entra_scope'):
            if n not in have:
                fields.append((n, 'Option<String>', 'None'))
                keys.append(f'{path}.{n}')
    for n, ty, df in EXTRA.get(path, []):
        if n in have: continue
        fields.append((n, ty, df)); keys.append(f'{path}.{n}' if path else n)
    body = ''.join(f'        {n}: {ty} = {df},\n' for n, ty, df in fields)
    out.append(f'section! {{\n    {camel(path)} {{\n{body}    }}\n}}\n')

emit('', d)
keys += ['model.'+m for m in 'default provider base_url api_key context_length default_headers extra_headers ollama_num_ctx session_affinity_header streaming max_tokens persist_switch_by_default providers entra region deployment deployment_name api_version azure_api_version auth_mode credentials credentials_path credentials_file profile aws_profile key_env api_key_env project_id entra_scope'.split()]
# the root struct must be emitted last in the file but is referenced first; order is irrelevant in Rust.
hdr = ('//! GENERATED from upstream `DEFAULT_CONFIG` (hermes_cli/config_defaults.py) plus the\n'
       '//! example-file-only keys; see `docs` in `schema.rs`. Do not edit by hand.\n\n'
       'use crate::schema::{ModelSection, Value, section};\n\n')
# Config doc
txt = hdr + '\n'.join(out)
txt += '\n/// Every leaf key path modelled by [`Config`] (dotted, as in `config_keys.tsv`).\npub const KEYS: &[&str] = &[\n' + ''.join(f'    {rs_str(k)},\n' for k in sorted(set(keys))) + '];\n'
target = os.path.join(ROOT, 'crates/config/src/schema_sections.rs')
if CHECK:
    if open(target).read() != txt:
        print('schema_sections.rs is stale; run: python3 -I scripts/config_schema/generate.py', file=sys.stderr)
        sys.exit(1)
    print('schema_sections.rs is up to date')
else:
    open(target, 'w').write(txt)
print(len(keys), 'leaves')

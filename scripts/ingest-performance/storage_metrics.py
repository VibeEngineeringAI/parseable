"""Linux local-store measurements for paced benchmark arms."""
import pathlib
import re

SYNC = ('fsync', 'fdatasync', 'syncfs', 'sync')
WRITE = ('write', 'writev', 'pwrite64', 'pwritev', 'pwritev2')
PHASES = ('encode_close_ms', 'sync_all_ms', 'journal_ms', 'publish_wait_ms')


def trace_command(summary, command):
    # Summary only. Never record request bodies or individual write buffers.
    return ['strace', '-f', '-c', '--seccomp-bpf', '--kill-on-exit', '-U', 'calls,name',
            '-e', 'trace=' + ','.join(SYNC + WRITE), '-o', str(summary), *command]


def tracee_pid(tracer):
    # At readiness the direct child has exec'd taskset and then Parseable.
    children = pathlib.Path(f'/proc/{tracer.pid}/task/{tracer.pid}/children')
    pid, = children.read_text().split()
    return int(pid)


def syscall_summary(path):
    calls = dict.fromkeys(SYNC + WRITE, 0)
    total = None
    for line in path.read_text().splitlines():
        fields = line.split()
        if len(fields) == 2 and fields[0].isdigit():
            count, name = fields
            if name == 'total':
                total = int(count)
            else:
                calls[name] = int(count)
    if total != sum(calls.values()) or not total:
        raise ValueError('missing or incomplete strace summary')
    return dict(by_syscall=calls, sync_calls=sum(calls[k] for k in SYNC),
                write_calls=sum(calls[k] for k in WRITE),
                scope='server startup through kill before restart, all file descriptors')


def conversion_summary(log, streams):
    """Aggregate completed groups and staged schema write attempts before restart."""
    totals = {s: dict(schema_writes=0, groups=0, **dict.fromkeys(PHASES, 0)) for s in streams}
    with log.open(errors='replace') as lines:
        for line in lines:
            line = re.sub(r'\x1b\[[0-9;]*m', '', line)
            if 'writing schema to path - ' in line:
                path = line.split('writing schema to path - ', 1)[1].strip().strip('"')
                stream = pathlib.Path(path).parent.name
                if stream in totals:
                    totals[stream]['schema_writes'] += 1
            elif 'Converted Arrow group' in line:
                fields = dict(re.findall(r'\b(\w+)=([^\s]+)', line))
                stream = fields['stream']
                if stream in totals:
                    totals[stream]['groups'] += 1
                    for key in PHASES:
                        totals[stream][key] += int(fields[key])
    for item in totals.values():
        if not item['groups']:
            # Older builds may lack the conversion event. Do not report zero timings.
            item.update(dict.fromkeys(PHASES))
        if not item['schema_writes']:
            item['schema_writes'] = None
    return totals


def disk_counters(pid):
    return {key: int(value) for line in pathlib.Path(f'/proc/{pid}/io').read_text().splitlines()
            for key, value in [line.split(':')] if key in ('read_bytes', 'write_bytes', 'syscw')}


def storage_summary(root, streams, rows, before, after):
    """Include warmup in both the IO interval and the persisted dataset denominator."""
    sizes = sorted(p.stat().st_size for stream in streams
                   for p in (root / 'data' / stream).rglob('*.parquet') if p.is_file())
    files = dict(count=len(sizes), total_bytes=sum(sizes))
    if sizes:
        for name, q in [('min', 0), ('p50', .5), ('p95', .95), ('p99', .99), ('max', 1)]:
            files[name + '_bytes'] = sizes[int(q * (len(sizes) - 1))]
    delta = {k: after[k] - before[k] for k in before}
    return dict(scope='server /proc/io before warmup through drain', rows=rows,
                disk_write_bytes_per_row=delta['write_bytes'] / rows,
                disk_read_bytes_per_row=delta['read_bytes'] / rows,
                parquet_bytes_per_row=sum(sizes) / rows, parquet_files=files, **delta)

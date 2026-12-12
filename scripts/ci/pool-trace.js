#!/usr/bin/env node
// Turn a pool trace (JSON lines written by the `pool-trace` cargo feature of nekoterm-core, or a
// hand-written one in specs/traces/) into TLA+ modules for specs/SshPoolTrace.tla.
//
//   pool-trace.js split <trace.ndjson> <outdir>
//       One PoolTraceData.tla per pool and share key, in <outdir>/<n>/, plus <outdir>/index.txt with
//       one line per module: <n> <events> <label>. Pools that used an operation the spec leaves out
//       (plain `register`) are skipped and listed in <outdir>/skipped.txt. Identical traces are
//       written once.
//   pool-trace.js event <trace.ndjson> <n>   (n-th module's event, for messages; see `show`)
//   pool-trace.js show <outdir>/<n>          the source lines of that module's events
//
// What the module holds: `Trace`, a sequence of uniform records (one per event, already renamed:
// calls 1..K, connections 1..M in the order they were opened), and the sizes the spec's constants
// are replaced with. Nothing in a trace is secret: counters, booleans and fixed words.
'use strict';
const fs = require('fs');
const path = require('path');

const KNOWN = new Set([
  'begin', 'reg_begin', 'unpooled', 'hit', 'retry', 'follower', 'leader', 'lead_ok', 'lead_err',
  'not_pooled', 'still_pooled', 'insert', 'follow_end', 'follow_retry', 'lease_ok', 'lease_miss',
  'clone', 'drop', 'detach', 'evict', 'detach_all', 'close_all', 'loss_watch', 'get_hit',
  'get_stale', 'finish',
]);

function readLines(file) {
  const out = [];
  fs.readFileSync(file, 'utf8').split('\n').forEach((line, i) => {
    line = line.trim();
    if (!line || line.startsWith('#')) return;
    let o;
    try {
      o = JSON.parse(line);
    } catch (e) {
      throw new Error(`${file}:${i + 1}: not JSON: ${e.message}`);
    }
    o.src = `${path.basename(file)}:${i + 1}`;
    out.push(o);
  });
  return out;
}

// Group the lines by pool and key. Events of kid 0 (detach_all, close_all) belong to every key of
// their pool.
function groups(lines) {
  const pools = new Map();
  for (const l of lines) {
    if (!pools.has(l.pool)) pools.set(l.pool, []);
    pools.get(l.pool).push(l);
  }
  const res = [];
  const skipped = [];
  for (const [pool, evs] of pools) {
    for (const e of evs) validate(e);
    evs.sort((a, b) => a.seq - b.seq);
    evs.forEach((e, i) => {
      if (e.seq !== i + 1) {
        const dup = i > 0 && evs[i - 1].seq === e.seq;
        throw new Error(`${e.src}: pool ${pool}: ${dup ? 'duplicate' : 'gap in'} seq (expected ${i + 1}, got ${e.seq}); a trace must be complete`);
      }
    });
    const bad = evs.find((e) => e.ev === 'unmodelled');
    if (bad) {
      skipped.push(`${pool}: uses ${bad.what} (not in the spec)`);
      continue;
    }
    const kids = [...new Set(evs.map((e) => e.kid).filter((k) => k !== 0))].sort((a, b) => a - b);
    for (const kid of kids) {
      res.push({ label: `${pool}/key${kid}`, events: evs.filter((e) => e.kid === kid || e.kid === 0) });
    }
  }
  return { res, skipped };
}

// Fields every event needs, and the extra ones per event (a clear message beats an undefined in a module).
const BASE = { pool: 'string', seq: 'number', ev: 'string', ep: 'number', kid: 'number' };
const KEYED = { ix: 'number', fl: 'number' }; // events with kid != 0
const NEED = {
  begin: ['call'], reg_begin: ['call', 'epoch'], unpooled: ['call'], hit: ['call', 'eid', 'leases'],
  retry: ['call', 'eid', 'phase', 'closed'], follower: ['call'], leader: ['call'], lead_ok: ['call'],
  lead_err: ['call', 'outcome'], not_pooled: ['call'], still_pooled: ['call', 'ok'],
  insert: ['call', 'ok', 'eid', 'old', 'old_closed'], follow_end: ['call', 'outcome'],
  follow_retry: ['call', 'outcome'], lease_ok: ['call', 'eid', 'leases'], lease_miss: ['call', 'eid', 'closed'],
  clone: ['eid', 'rec', 'leases'], drop: ['eid', 'leases', 'closed'], detach: ['eid', 'was_index'],
  evict: ['eid'], detach_all: [], close_all: [], loss_watch: ['eid', 'rec', 'was_index'],
  get_hit: ['eid', 'leases'], get_stale: ['eid', 'phase', 'closed'], finish: ['call'], unmodelled: ['what'],
};
function validate(e) {
  const where = e.src;
  for (const [k, t] of Object.entries(BASE)) {
    if (typeof e[k] !== t) throw new Error(`${where}: field "${k}" is missing or not a ${t}`);
  }
  if (!Number.isInteger(e.seq) || e.seq < 1) throw new Error(`${where}: seq must be a positive integer`);
  const need = NEED[e.ev];
  if (!need) throw new Error(`${where}: unknown event "${e.ev}"`);
  if (e.kid !== 0) {
    for (const k of Object.keys(KEYED)) {
      if (typeof e[k] !== 'number') throw new Error(`${where}: event "${e.ev}" of key ${e.kid} lacks "${k}"`);
    }
  }
  for (const k of need) {
    if (e[k] === undefined) throw new Error(`${where}: event "${e.ev}" lacks field "${k}"`);
  }
}

const B = (v) => (v ? 'TRUE' : 'FALSE');
const S = (v) => JSON.stringify(v);

// Rename one group's events into spec terms and emit the module text.
function module_(events, prefix) {
  if (prefix !== undefined) events = events.slice(0, prefix);
  const calls = new Map(); // raw call id -> 1..K
  const callOf = (raw) => {
    if (!raw) return 0;
    if (!calls.has(raw)) calls.set(raw, calls.size + 1);
    return calls.get(raw);
  };
  const callConn = new Map(); // call -> conn opened by it (not yet inserted)
  const eidConn = new Map(); // entry id -> conn
  let conns = 0;
  const connOfEid = (e, eid) => {
    if (!eid) return 0;
    if (!eidConn.has(eid)) throw new Error(`${e.src}: ${e.ev} names entry ${eid} that no insert created`);
    return eidConn.get(eid);
  };
  let maxEp = 0;
  const recs = [];
  events.forEach((e, idx) => {
    const call = callOf(e.call);
    maxEp = Math.max(maxEp, e.ep || 0);
    const r = {
      ev: e.ev, call, n: 0, old: 0, ep: e.ep || 0, ix: 0, fl: e.fl ? 1 : 0, hk: e.kid ? 1 : 0,
      leases: 0, cn: 0, cl: 0, ok: false, rec: false, was: false, phase: '', outcome: '',
      epoch: 0, src: e.src,
    };
    if (e.ev === 'lead_ok') {
      callConn.set(call, ++conns);
      r.n = conns;
    } else if (e.ev === 'reg_begin') {
      callConn.set(call, ++conns);
      r.n = conns;
      r.epoch = e.epoch;
    } else if (e.ev === 'insert') {
      r.ok = !!e.ok;
      if (e.ok) {
        const n = callConn.get(call);
        if (!n) throw new Error(`${e.src}: insert by call ${e.call} that opened no connection`);
        eidConn.set(e.eid, n);
        r.n = n;
        if (e.old) {
          r.old = connOfEid(e, e.old);
          r.cn = r.old;
          r.cl = e.old_closed ? 1 : 2;
        }
      } else {
        r.n = callConn.get(call) || 0;
      }
    } else if (e.eid) {
      r.n = connOfEid(e, e.eid);
    }
    if (e.kid && e.ix) r.ix = connOfEid(e, e.ix);
    switch (e.ev) {
      case 'hit':
      case 'clone':
      case 'get_hit':
      case 'lease_ok':
        r.leases = e.leases;
        r.rec = e.rec === undefined ? true : !!e.rec;
        break;
      case 'drop':
        r.leases = e.leases;
        if (e.leases === 0) {
          r.cn = r.n;
          r.cl = e.closed ? 1 : 2;
        }
        break;
      case 'retry':
      case 'get_stale':
        r.phase = e.phase;
        r.cn = r.n;
        r.cl = e.closed ? 1 : 2;
        break;
      case 'lease_miss':
        r.cn = r.n;
        r.cl = e.closed ? 1 : 0;
        break;
      case 'loss_watch':
        r.rec = !!e.rec;
        r.was = !!e.was_index;
        r.cn = r.n;
        r.cl = 1;
        break;
      case 'detach':
        r.was = !!e.was_index;
        break;
      case 'lead_err':
      case 'follow_end':
        r.outcome = e.outcome;
        break;
      case 'follow_retry':
        r.outcome = e.outcome === 'Ready' ? 'ready' : e.outcome;
        break;
      case 'still_pooled':
        r.ok = !!e.ok;
        break;
      default:
    }
    if (e.ev === 'clone') r.rec = !!e.rec;
    recs.push(r);
  });

  // Clients: the most acquire calls in progress at once.
  let live = 0;
  let clients = 1;
  for (const r of recs) {
    if (r.ev === 'begin' || r.ev === 'reg_begin') live++;
    if (r.ev === 'finish') live--;
    clients = Math.max(clients, live);
  }
  const rows = recs.map((r) =>
    `  [ev |-> ${S(r.ev)}, call |-> ${r.call}, n |-> ${r.n}, old |-> ${r.old}, ep |-> ${r.ep}, ix |-> ${r.ix}, ` +
    `fl |-> ${r.fl}, hk |-> ${r.hk}, leases |-> ${r.leases}, cn |-> ${r.cn}, cl |-> ${r.cl}, ok |-> ${B(r.ok)}, ` +
    `rec |-> ${B(r.rec)}, was |-> ${B(r.was)}, phase |-> ${S(r.phase)}, outcome |-> ${S(r.outcome)}, ` +
    `epoch |-> ${r.epoch}, src |-> ${S(r.src)}]`);
  const text = [
    '---- MODULE PoolTraceData ----',
    '\\* Generated by scripts/ci/pool-trace.js from a pool trace. Do not edit; not checked in.',
    'EXTENDS Naturals, Sequences',
    `NClients == ${clients}`,
    `NConns == ${Math.max(conns, 1)}`,
    `NCalls == ${Math.max(calls.size, 1)}`,
    `NEpoch == ${maxEp}`,
    'Trace == <<',
    rows.join(',\n'),
    '>>',
    '====',
    '',
  ].join('\n');
  return { text, count: recs.length };
}

function main(argv) {
  const [cmd, a, b, c] = argv;
  if (cmd === 'split') {
    const lines = readLines(a);
    const { res, skipped } = groups(lines);
    fs.rmSync(b, { recursive: true, force: true });
    fs.mkdirSync(b, { recursive: true });
    const seen = new Map();
    const index = [];
    let n = 0;
    for (const g of res) {
      const { text, count } = module_(g.events);
      // Identical shapes (the same events, whatever their source lines) need one check.
      const shape = text.replace(/src \|-> "[^"]*"/g, '');
      if (seen.has(shape)) continue;
      seen.set(shape, g.label);
      n++;
      fs.mkdirSync(path.join(b, String(n)));
      fs.writeFileSync(path.join(b, String(n), 'PoolTraceData.tla'), text);
      fs.writeFileSync(path.join(b, String(n), 'events.json'), JSON.stringify(g.events));
      index.push(`${n} ${count} ${g.label}`);
    }
    fs.writeFileSync(path.join(b, 'index.txt'), index.join('\n') + (index.length ? '\n' : ''));
    fs.writeFileSync(path.join(b, 'skipped.txt'), skipped.join('\n') + (skipped.length ? '\n' : ''));
    console.log(`pool-trace: ${lines.length} events, ${res.length} pool/key traces, ${n} distinct, ${skipped.length} pools skipped`);
  } else if (cmd === 'prefix') {
    // prefix <outdir>/<n> <k>: PoolTraceData.tla with the first k events, to stdout.
    const events = JSON.parse(fs.readFileSync(path.join(a, 'events.json'), 'utf8'));
    process.stdout.write(module_(events, Number(b)).text);
  } else if (cmd === 'show') {
    // show <outdir>/<n> <k>: the source line of the k-th event (1-based) and the two before it.
    const events = JSON.parse(fs.readFileSync(path.join(a, 'events.json'), 'utf8'));
    const k = Number(b);
    for (let i = Math.max(0, k - 3); i < Math.min(events.length, k); i++) {
      const { src, ...rest } = events[i];
      console.log(`${i + 1 === k ? '>>' : '  '} event ${i + 1} (${src}): ${JSON.stringify(rest)}`);
    }
  } else {
    console.error('usage: pool-trace.js split <trace.ndjson> <outdir> | prefix <dir> <k> | show <dir> <k>');
    process.exit(2);
  }
}

try {
  main(process.argv.slice(2));
} catch (e) {
  console.error(`pool-trace: ${e.message}`);
  process.exit(1);
}

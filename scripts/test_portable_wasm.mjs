import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {pathToFileURL} from 'node:url';
const path = process.argv[2] ?? 'target/portable-example/portable_wasm.js';
const wasm = await import(pathToFileURL(path));
await wasm.default({module_or_path: await readFile(path.replace(/\.js$/, '_bg.wasm'))});
const sha = data => new Uint8Array(createHash('sha256').update(data).digest());

// This demo owns the private object and the only write lease. A real backend
// must perform its fencing check atomically with each mutation.
class Host {
  data = null;
  archive = null;
  revision = 0n;
  persisted = 0n;
  sealed = false;
  epoch = 0;
  log = [];
  open() {
    const epoch = ++this.epoch;
    return async (op, value, arg) => {
      assert.equal(typeof value, 'string');
      const n = BigInt(value);
      this.log.push([op,n]);
      await Promise.resolve();
      if (op === 'append' && this.hold) await this.hold();
      if (this.epoch !== epoch) throw 'conflict';
      switch (op) {
        case 'inspect':
          if (this.archive && BigInt(this.archive.length) > n) throw 'quota';
          return ['demo', this.data?.length.toString() ?? null, this.archive,
            this.sealed,true,true,true,true,true];
        case 'create':
          if (this.data || this.revision !== 1n) throw 'conflict';
          this.data = new Uint8Array();
          break;
        case 'read':
          // Convert only after bounding by the exact in-memory array length.
          if (n > BigInt(this.data.length)) throw 'corrupt';
          assert.ok(arg <= 256 * 1024);
          return this.data.slice(Number(n),Number(n)+Math.min(8191,arg));
        case 'truncate':
          if (this.sealed || n >= BigInt(this.data.length)) throw 'conflict';
          this.data = this.data.slice(0,Number(n));
          break;
        case 'append': {
          if (this.sealed || n !== BigInt(this.data.length)) throw 'conflict';
          const count = Math.min(arg.length,16383);
          const data = new Uint8Array(this.data.length+count);
          data.set(this.data);
          data.set(arg.subarray(0,count),this.data.length);
          this.data = data;
          return count.toString();
        }
        case 'persist':
          assert.equal(n,BigInt(this.data.length));
          this.persisted = n;
          break;
        case 'commit':
          if (n !== this.revision) throw 'conflict';
          if (this.fail === n) { this.fail = null; throw 'quota'; }
          this.archive = arg.slice();
          this.revision++;
          if (this.lost === this.revision) throw 'unknown';
          break;
        case 'seal':
          if (n !== BigInt(this.data.length) || this.persisted !== n) throw 'corrupt';
          assert.deepEqual(arg,sha(this.data));
          this.sealed = true;
          break;
        default: assert.fail(op);
      }
    };
  }
  run(profile) {
    const recorder = new wasm.PortableRecorder(profile,this.archive ?? undefined);
    return recorder.run(this.open()).finally(() => recorder.free());
  }
}

const digests = [];
for (const profile of ['video','embedded','fmp4','audio','external','aes']) {
  const expected = await wasm.baseline(profile);
  const host = new Host();
  host.fail = 2n;
  await assert.rejects(host.run(profile),/Checkpoint, Quota/);
  const end = host.data.length;
  host.log = [];
  await host.run(profile);
  assert.ok(host.log.some(([op,n]) => op === 'truncate' && n < BigInt(end)));
  assert.deepEqual(host.data,expected);
  assert.ok(host.sealed);
  host.log = [];
  assert.equal(await host.run(profile),'0');
  assert.ok(host.log.every(([op]) => ['inspect','read'].includes(op)));
  const line = [profile,host.data.length,Buffer.from(sha(host.data)).toString('hex')].join(' ');
  digests.push(line);
  console.log(line);
  if (process.env.HLS_PORTABLE_FFPROBE) {
    const result = spawnSync('ffprobe', ['-v','error','-count_packets','-show_streams',
      '-of','json','-i','pipe:0'], {input:host.data});
    assert.equal(result.status,0,String(result.stderr));
    const {streams} = JSON.parse(result.stdout);
    assert.ok(streams.length > 0 && streams.every(s => Number(s.nb_read_packets) > 0));
    console.log(streams.map(s => [s.codec_name,s.time_base,s.nb_read_packets]));
  }
}

if (process.argv[3]) {
  assert.equal(digests.join('\n'), (await readFile(process.argv[3],'utf8')).trim());
}
for (const length of ['18446744073709551616',9007199254740992]) {
  const recorder = new wasm.PortableRecorder('video');
  await assert.rejects(recorder.run(async op => {
    assert.equal(op,'inspect');
    return ['demo',length,null,false,true,true,true,true,true];
  }),/Unsupported/);
  recorder.free();
}

const host = new Host();
host.lost = 3n;
await assert.rejects(host.run('video'),/Uncertain/);
// A one-byte status change above Number.MAX_SAFE_INTEGER must be visible
// to the second inspection. Neither a truncate nor an append is authorized.
const probe = new wasm.PortableRecorder('video',host.archive);
const inspect = host.open();
let length = 9007199254740993n;
await assert.rejects(probe.run(async (op,value,arg) => {
  assert.ok(['inspect','read'].includes(op));
  const result = await inspect(op,value,arg);
  if (op === 'inspect') result[1] = (length--).toString();
  return result;
}),/ResumeConflict/);
probe.free();
assert.equal(length,9007199254740991n);

const stale = host.open();
const old = new wasm.PortableRecorder('video',host.archive);
let release, started;
const entered = new Promise(resolve => { started = resolve; });
host.hold = () => new Promise(resolve => { release = resolve; started(); });
const blocked = old.run(host.open());
await entered;
host.hold = null;
await assert.rejects(stale('append','0',new Uint8Array(1)),e=>e==='conflict');
old.cancel();
await assert.rejects(blocked,/Cancelled/);
old.free();
await host.run('video');
const saved = host.archive.slice();
release();
await new Promise(resolve => setTimeout(resolve,0));
assert.deepEqual(host.data,await wasm.baseline('video'));
assert.deepEqual(host.archive,saved);
assert.equal(host.revision,7n);
console.log('late Promise fenced, Completed unchanged');

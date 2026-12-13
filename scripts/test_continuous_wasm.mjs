import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import {pathToFileURL} from 'node:url';
const modulePath=process.argv[2]??'target/continuous-example/continuous_wasm.js';
const root=process.argv[3]??'.';
const wasm=await import(pathToFileURL(path.resolve(modulePath)));
await wasm.default({module_or_path:await fs.readFile(modulePath.replace(/\.js$/,'_bg.wasm'))});
const folder=path.join(root,'tests/fixtures/sample_crypto/fmp4_avc_clear');const resources={};
for(const file of await fs.readdir(folder))if(file.endsWith('.mp4')||file.endsWith('.m4s'))resources['https://example.test/'+file]=new Uint8Array(await fs.readFile(path.join(folder,file)));
const recorder=new wasm.Recorder(resources);
const text=(await fs.readFile(path.join(folder,'input.m3u8'),'utf8')).replace('#EXT-X-ENDLIST','').replace(/#EXT-X-PLAYLIST-TYPE:.*\n/,'');
await recorder.accept(text,'https://example.test/input.m3u8','9007199254740993');
const before=JSON.parse(recorder.metrics());
assert.equal(before.scope,'session');
assert.equal(before.inputs[0].downloaded_bytes,'0');
const resize=(concurrency,buffer_bytes)=>JSON.parse(recorder.set_download_window(JSON.stringify({concurrency,buffer_bytes})));
assert.deepEqual(before.download_window,{revision:'0',concurrency:4,buffer_bytes:'67108864',over_target:false});
for(const bad of [[0,'1'],[2,'1'],[4294967297,'1'],[1.25,'1'],[1,'18446744073709551616'],[1,123]]) {
  assert.throws(()=>resize(...bad));
}
assert.deepEqual(JSON.parse(recorder.metrics()),before);
const applied=resize(4,'18446744073709551615');
assert.equal(applied.buffer_bytes,'18446744073709551615');
assert.equal(applied.revision,'1');
assert.deepEqual(resize(4,applied.buffer_bytes),applied);
let size=0,calls=0;
const sink=new WritableStream({async write(bytes){
  calls++;
  size+=bytes.length;
  if(calls===1){
    const frozen=JSON.parse(recorder.metrics()).downloads;
    const serial=resize(1,'1');
    assert.equal(serial.over_target,true);
    assert.deepEqual(JSON.parse(recorder.metrics()).download_window,serial);
    await new Promise(r=>setTimeout(r,0));
    assert.deepEqual(JSON.parse(recorder.metrics()).downloads,frozen);
    recorder.stop();
    assert.throws(()=>resize(2,'33554432'));
  }
}}).getWriter();
const report=JSON.parse(await recorder.run(bytes=>sink.write(bytes)));await sink.close();
if(report.media.end_reason!=='Stop'||BigInt(report.media.bytes_written)!==BigInt(size)||calls<2)throw new Error('continuous example failed');
const after=JSON.parse(recorder.metrics());
assert.throws(()=>resize(1,'1'));
assert.deepEqual(after.download_window,{revision:'2',concurrency:1,buffer_bytes:'1',over_target:false});
assert.deepEqual(after.inputs,report.media.inputs);
assert.deepEqual(after.downloads,report.media.downloads);
assert.equal(after.bytes_written,String(size));
assert.equal(after.downloads.reserved_bytes,'0');
assert.equal(after.inputs[0].map_bytes,String(resources['https://example.test/init.mp4'].length));
const media=Object.entries(resources).filter(([name])=>name.endsWith('.m4s')).reduce((sum,[,data])=>sum+data.length,0);
assert.equal(after.inputs[0].committed_bytes,String(media));
assert.equal(after.inputs[0].downloaded_bytes,String(media));
recorder.free();console.log(JSON.stringify({status:'PASS',bytes:size,writes:calls}));

import init from '../../target/runtime/pkg/hls_engine_runtime_tests.js';
import { verify as playlist } from './playlist.mjs';
import { verify as probe } from './probe.mjs';
import { verify as aac } from './aac.mjs';
import { verify as keys } from './keys.mjs';
import { verify as subtitles } from './subtitles.mjs';
import { verify as resources } from './resources.mjs';
import { verify as samples } from './samples.mjs';
import { verify as continuous, verifyWindow as download_window } from './continuous.mjs';
import { verify as multitrack } from './multitrack.mjs';
import { verify as engine_gcm } from './engine_gcm.mjs';

export async function verify(wasm, progress = () => {}) {
  progress({phase:'wasm-init',status:'start'});
  const module = await init(wasm ? { module_or_path: wasm } : undefined);
  const results = {};
  for (const [name, run] of Object.entries({playlist,probe,aac,keys,resources,samples,continuous,download_window,multitrack,engine_gcm,subtitles})) {
    progress({phase:name,status:'start'});
    results[name] = await run(module.memory);
    progress({phase:name,status:'complete'});
  }
  return {
    profile: {samples: results.samples.profile, continuous: results.continuous.profile, multitrack: results.multitrack.profile},
    report: Object.fromEntries(Object.entries(results).map(([name, result]) => [name, result.report])),
    bridge: Object.fromEntries(Object.entries(results).map(([name, result]) => [name, result.bridge])),
  };
}

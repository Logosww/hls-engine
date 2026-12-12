import { probe_suite } from '../../target/runtime/pkg/hls_engine_runtime_tests.js';

export async function verify() {
  const wire = await probe_suite();
  const report = JSON.parse(wire);
  const {reports, error} = report;
  if (reports[0].inputs[0].positions[0].slot.sequence !== '9007199254740993' ||
      reports[2].usage.map_bytes !== '4096' || reports[2].usage.media_bytes !== '61440' ||
      reports[3].usage.resource_reads !== 1 || reports[4].usage.resource_reads !== 2 ||
      reports[5].inputs[1].stop_reason !== 'read_limit' || reports[7].status !== 'unsupported' ||
      reports[9].inputs[0].positions[0].protection !== 'cenc' ||
      reports[10].inputs[0].positions[0].protection !== 'cbcs' ||
      error.resource !== 'read' || /secret|private\.test|signature/.test(wire)) {
    throw new Error('Probe bridge contract failed');
  }
  return {report, bridge: {cases: reports.length, redacted: true, wideIntegers: true}};
}

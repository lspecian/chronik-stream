import http from 'k6/http';
import { check } from 'k6';
import { Rate, Trend } from 'k6/metrics';

// Vector and hybrid search over a vector-enabled topic. Each request embeds
// its query text server-side (the configured embedding provider), so latency
// includes one embedding call.
const BASE = __ENV.CHRONIK_URL;
const TOPIC = __ENV.TOPIC;
const MODE = __ENV.MODE || 'vector'; // vector | hybrid
const errors = new Rate('errors');
const latency = new Trend('query_latency', true);
const queries = [
  'disk I/O error on device', 'network interface went down', 'kernel panic not syncing',
  'memory allocation failure', 'tftp client does not accept options', 'unable to look up public pickup',
  'ECC memory error corrected', 'CPU temperature above threshold', 'connection timed out to host',
  'authentication failure for root', 'NFS server not responding', 'out of memory killed process',
];
export const options = {
  summaryTrendStats: ['avg', 'med', 'p(95)', 'p(99)', 'max'],
  scenarios: {
    low: { executor: 'constant-vus', vus: 10, duration: '60s' },
    high: { executor: 'constant-vus', vus: 50, duration: '60s', startTime: '70s' },
  },
};
export default function () {
  const q = queries[Math.floor(Math.random() * queries.length)];
  const body = MODE === 'hybrid' ? { query: q, k: 10, vector_weight: 0.7 } : { query: q, k: 10 };
  const res = http.post(`${BASE}/_vector/${TOPIC}/${MODE === 'hybrid' ? 'hybrid' : 'search'}`, JSON.stringify(body),
    { headers: { 'Content-Type': 'application/json' }, timeout: '30s', tags: { scenario_vus: __ENV.K6_SCENARIO || '' } });
  const ok = check(res, { '200 with hits': (r) => r.status === 200 && (r.body || '').includes('"results"') || (r.body || '').includes('"hits"') });
  errors.add(!ok);
  latency.add(res.timings.duration);
}

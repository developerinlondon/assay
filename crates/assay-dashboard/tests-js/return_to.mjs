import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const assets = join(dirname(fileURLToPath(import.meta.url)), '..', 'assets', 'auth');
const evil = [
  '/.//evil.example/x',
  '/%2e//evil.example/x',
  '/x/..//evil.example/x',
  'https://auth.neutronid.ai//evil.example/x',
  '//evil.example/x',
  'https://evil.example/x',
];
const good = '/auth/device?user_code=A';
const cases = [
  ['signup.js', null],
  ['login.js', '/'],
];

let failed = false;
for (const [file, refused] of cases) {
  const src = readFileSync(join(assets, file), 'utf8');
  const start = src.indexOf('function safeReturnTo');
  const end = src.indexOf('\n  }\n', start) + 4;
  if (start < 0 || end < start) throw new Error(`${file}: safeReturnTo not found`);
  const window = { location: { origin: 'https://auth.neutronid.ai' } };
  const safeReturnTo = new Function('window', `${src.slice(start, end)}\nreturn safeReturnTo;`)(window);
  for (const raw of evil) {
    const got = safeReturnTo(raw);
    if (got !== refused) {
      console.error(`LEAK ${file}: ${raw} -> ${got}`);
      failed = true;
    }
  }
  const ok = safeReturnTo(good);
  if (ok !== `https://auth.neutronid.ai${good}`) {
    console.error(`BROKEN ${file}: ${good} -> ${ok}`);
    failed = true;
  }
}
process.exit(failed ? 1 : 0);

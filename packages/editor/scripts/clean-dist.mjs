import { existsSync, readdirSync, rmSync } from 'node:fs';
import { join } from 'node:path';

const distRoot = join(import.meta.dirname, '..', 'dist');
if (existsSync(distRoot)) {
  for (const entry of readdirSync(distRoot)) {
    rmSync(join(distRoot, entry), { recursive: true, force: true });
  }
}

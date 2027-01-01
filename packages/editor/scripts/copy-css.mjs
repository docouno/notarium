import { copyFileSync, mkdirSync, readdirSync } from 'node:fs';
import { dirname, join, relative } from 'node:path';

const srcRoot = join(import.meta.dirname, '..', 'src');
const distRoot = join(import.meta.dirname, '..', 'dist');

function walk(dir) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const fullPath = join(dir, entry.name);
    if (entry.isDirectory()) {
      walk(fullPath);
    } else if (entry.isFile() && entry.name.endsWith('.css')) {
      const target = join(distRoot, relative(srcRoot, fullPath));
      mkdirSync(dirname(target), { recursive: true });
      copyFileSync(fullPath, target);
    }
  }
}

walk(srcRoot);

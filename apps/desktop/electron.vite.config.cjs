const { resolve } = require('node:path');
module.exports = async () => {
  const { devkitWorkspaceSource } = await import('@docouno/env/vite');
  const { clientOutput } = await import('../../scripts/client-chunks.mjs');
  const { default: react } = await import('@vitejs/plugin-react');
  return {
    main: { build: { outDir: 'dist/main' } },
    preload: {
      build: {
        outDir: 'dist/preload',
        rolldownOptions: { output: { entryFileNames: 'index.cjs', format: 'cjs' } },
      },
    },
    renderer: {
      plugins: [devkitWorkspaceSource(__dirname), react()],
      cacheDir: resolve(__dirname, 'node_modules/.cache/devkit-electron-vite'),
      resolve: { dedupe: ['react', 'react-dom', '@docouno/unica'] },
      server: { port: 5173, strictPort: true },
      build: {
        outDir: resolve(__dirname, 'dist/renderer'),
        minify: true,
        // The renderer only loads fonts from its own origin, including small subsets.
        /** @param {string} file */
        assetsInlineLimit: (file) => (file.endsWith('.woff2') ? false : undefined),
        rolldownOptions: { output: clientOutput },
      },
    },
  };
};

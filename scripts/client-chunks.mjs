// Keep the shared runtime and UI out of route and translation chunks in both renderers.
export const clientOutput = {
  strictExecutionOrder: true,
  codeSplitting: {
    groups: [
      {
        name: 'react',
        test: /\/node_modules\/(?:react|react-dom|scheduler)\//,
      },
      {
        name: 'unica',
        test: /\/node_modules\/@docouno\/unica\/dist\//,
        maxSize: 400_000,
      },
    ],
  },
};

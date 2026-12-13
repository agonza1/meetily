'use client';

import { useEffect, useState } from 'react';
import { getVersion } from '@tauri-apps/api/app';
import { isTauri } from '@tauri-apps/api/core';
import packageInfo from '../../package.json';

export function AppVersion() {
  const [version, setVersion] = useState(packageInfo.version);

  useEffect(() => {
    if (isTauri()) {
      void getVersion().then(setVersion).catch(console.error);
    }
  }, []);

  return <>v{version}-agonza1</>;
}

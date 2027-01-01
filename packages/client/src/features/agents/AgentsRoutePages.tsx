import type { ReactElement } from 'react';
import { Navigate, useParams } from 'react-router';
import { abilitiesRoute } from '../../app/routePaths.js';
import type { AbilityKind, AbilitySource } from '../../data/types.js';
import { AbilityDetailPage } from './AbilityDetailPage.js';
import { AbilityLibraryPage } from './AbilityLibraryPage.js';
import { ContextPage } from './ContextPage.js';

export function RolesLibraryRoute(): ReactElement {
  return <AbilityLibraryPage kind="role" />;
}

export function SkillsLibraryRoute(): ReactElement {
  return <AbilityLibraryPage kind="skill" />;
}

export function NewAbilityRoute({ kind }: { readonly kind: AbilityKind }): ReactElement {
  return <AbilityDetailPage kind={kind} mode="new" />;
}

export function AbilityDetailRoute({
  kind,
  source,
}: {
  readonly kind: AbilityKind;
  readonly source: AbilitySource;
}): ReactElement {
  const { locator = '' } = useParams<{ locator: string }>();
  return <AbilityDetailPage kind={kind} mode="detail" source={source} locator={locator} />;
}

export function ContextScopeRoute(): ReactElement {
  const { scope } = useParams<{ scope?: string }>();
  if (scope === 'personal') {
    return <Navigate to="/agents/context" replace />;
  }
  return <ContextPage scope={scope ?? 'personal'} />;
}

export function AgentsIndexRedirect(): ReactElement {
  return <Navigate to={abilitiesRoute('role')} replace />;
}

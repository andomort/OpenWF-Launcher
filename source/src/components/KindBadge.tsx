import type { CatalogKind } from "../api";
import { KIND_LABELS } from "../catalogDisplay";

export function KindBadge({ kind }: { kind: CatalogKind }) {
  return <span className={`kind-badge kind-${kind}`}>{KIND_LABELS[kind]}</span>;
}

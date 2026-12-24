import type { CatalogEntry, NoteLink } from "../api";
import {
  KIND_LABELS,
  type Installability,
  type KnownIssues,
} from "../catalogDisplay";

interface VersionTableProps {
  entries: CatalogEntry[];
  installability: ReadonlyMap<string, Installability>;
  knownIssues: ReadonlyMap<string, KnownIssues>;
  archiveNoteLinks: ReadonlyMap<string, readonly NoteLink[]>;
  checkingOneClick?: boolean;
  selectedId: string | null;
  onSelect: (stableId: string) => void;
}

export function VersionTable({
  entries,
  installability: installabilityByEntry,
  knownIssues: knownIssuesByEntry,
  archiveNoteLinks: archiveNoteLinksByEntry,
  checkingOneClick = false,
  selectedId,
  onSelect,
}: VersionTableProps) {
  if (entries.length === 0) {
    return (
      <div className="empty-state">
        {checkingOneClick ? (
          <>
            <strong>Checking installability…</strong>
            <span>Readiness is loading for this filter.</span>
          </>
        ) : (
          <>
            <strong>No matches</strong>
            <span>Try a different search or filter.</span>
          </>
        )}
      </div>
    );
  }

  return (
    <div className="table-scroll">
      <table className="version-table">
        <thead>
          <tr>
            <th scope="col">Version</th>
            <th scope="col">Installability</th>
            <th scope="col">Release</th>
            <th scope="col">Build / manifest</th>
          </tr>
        </thead>
        <tbody>
          {entries.map((entry) => {
            const selected = entry.stableId === selectedId;
            const installability = installabilityByEntry.get(entry.stableId);
            const knownIssues = knownIssuesByEntry.get(entry.stableId);
            const hasUnhandledNoteLinks =
              (archiveNoteLinksByEntry.get(entry.stableId)?.length ?? 0) > 0;
            return (
              <tr
                key={entry.stableId}
                className={selected ? "is-selected" : undefined}
                onClick={() => onSelect(entry.stableId)}
              >
                <td>
                  <button
                    type="button"
                    className="version-select"
                    aria-pressed={selected}
                    onClick={(event) => {
                      event.stopPropagation();
                      onSelect(entry.stableId);
                    }}
                  >
                    {entry.versionText || entry.archiveId}
                  </button>
                </td>
                <td>
                  {installability ? (
                    <span
                      className={`installability-badge is-${installability.status}`}
                      title={installability.title}
                    >
                      {installability.label}
                    </span>
                  ) : (
                    <span className="installability-badge is-checking" title="Checking installability.">
                      Checking…
                    </span>
                  )}
                </td>
                <td>
                  <span className="release-title" title={entry.title}>
                    {entry.title}
                  </span>
                  <span className="release-subline">
                    <span>{KIND_LABELS[entry.kind]}</span>
                    {knownIssues?.hasIssues ? (
                      <>
                        <span aria-hidden="true">·</span>
                        <span
                          className="known-issue-badge"
                          role="note"
                          tabIndex={0}
                          title={knownIssues.summary ?? undefined}
                          aria-label={`Warning: ${knownIssues.summary ?? knownIssues.badgeLabel ?? "Known issue"}`}
                        >
                          <span aria-hidden="true">⚠</span> {knownIssues.badgeLabel}
                        </span>
                      </>
                    ) : hasUnhandledNoteLinks ? (
                      <>
                        <span aria-hidden="true"> · </span>
                        <span>Note</span>
                      </>
                    ) : null}
                  </span>
                </td>
                <td>
                  <span
                    className="mono-cell"
                    title={entry.buildLabel ?? entry.archiveId}
                  >
                    {entry.buildLabel ?? entry.archiveId}
                  </span>
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

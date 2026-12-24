import { useCallback, useEffect, useRef, useState } from "react";

import { type JobView, getJob } from "./api";

/**
 * Follow one active operation and refresh the owning view when it ends.
 *
 * Polls stay active while the owning view is hidden so completion callbacks
 * still fire. Each poll waits for the previous status read before scheduling
 * the next one, preventing an older response from overwriting a newer result.
 */
export function useTrackedJob(onFinished: () => void | Promise<void>) {
  const [job, setJob] = useState<JobView | null>(null);
  const finished = useRef<string | null>(null);
  const activeId = job?.status === "running" ? job.id : null;

  useEffect(() => {
    if (!activeId) return;
    let stopped = false;
    let timer: number | undefined;

    const poll = async () => {
      try {
        const next = await getJob(activeId);
        if (stopped) return;
        setJob(next);
        if (next.status !== "running") {
          if (finished.current !== next.id) {
            finished.current = next.id;
            void onFinished();
          }
          return;
        }
      } catch {
        // A transient status-read failure should not hide an active operation.
      }
      if (!stopped) {
        timer = window.setTimeout(() => void poll(), 250);
      }
    };

    timer = window.setTimeout(() => void poll(), 250);
    return () => {
      stopped = true;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [activeId, onFinished]);

  const dismiss = useCallback(() => {
    finished.current = null;
    setJob(null);
  }, []);

  return { job, setJob, dismiss };
}

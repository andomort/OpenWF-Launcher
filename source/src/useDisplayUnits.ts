import { createContext, useContext } from "react";

import type { DisplayUnits } from "./units";

interface DisplayUnitsContextValue {
  units: DisplayUnits;
  update: (units: DisplayUnits) => void;
}

/** Shared live display-unit preferences, provided once by App. */
export const DisplayUnitsContext = createContext<DisplayUnitsContextValue | null>(null);

function useDisplayUnitsContext(): DisplayUnitsContextValue {
  const context = useContext(DisplayUnitsContext);
  if (!context) {
    throw new Error("DisplayUnitsContext is missing above this view.");
  }
  return context;
}

export function useDisplayUnits(): DisplayUnits {
  return useDisplayUnitsContext().units;
}

export function useUpdateDisplayUnits(): (units: DisplayUnits) => void {
  return useDisplayUnitsContext().update;
}

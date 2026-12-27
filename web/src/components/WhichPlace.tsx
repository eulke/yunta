import { offeredPlaces, type Place } from "../protocol/client";
import { ErrorBanner } from "./StateNotice";
import { Button } from "./ui";

/** Why a request was refused, with the places it can be for when that is what it lacks. */
export function WhichPlace({
  error,
  disabled,
  onChoose,
}: {
  error: unknown;
  disabled?: boolean | undefined;
  /** Sends the request again, for `place`. */
  onChoose: (place: Place) => void;
}) {
  const places = offeredPlaces(error);
  return (
    <ErrorBanner
      error={error}
      action={
        places.length > 0
          ? places.map((place) => {
              const id = "workspace" in place ? place.workspace : place.project;
              return (
                <Button key={id} size="sm" disabled={disabled} onClick={() => onChoose(place)}>
                  Select {id}
                </Button>
              );
            })
          : null
      }
    />
  );
}

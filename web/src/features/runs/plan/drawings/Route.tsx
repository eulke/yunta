import { useState } from "react";
import type { RouteMap, RoutePin } from "../../../../protocol/generated";
import { PlainText } from "../../PlainText";

/** The circle of a number on the map, which its rim makes a point wider. */
const PIN = 9;
/** The dot of a place that no row names. */
const DOT = 4;

/** The days of a trip over their map, tied by the numbers of the places they go to. */
export function Route({ map }: { map: RouteMap }) {
  const [pointed, setPointed] = useState<number | null>(null);
  const markOf = ({ number, shade }: RoutePin) => ({
    className: "plan-pin",
    "data-shade": shade,
    "data-pointed": number === pointed,
    onPointerEnter: () => setPointed(number),
    onPointerLeave: () => setPointed(null),
  });
  return (
    <div className="plan-route">
      <Ground map={map} markOf={markOf} />
      <ol>
        {map.days.map(({ name, goes, rows }) => (
          <li key={name}>
            <h4>
              <PlainText text={name} />
            </h4>
            {goes ? (
              <p>
                <PlainText text={goes} />
              </p>
            ) : null}
            <dl>
              {rows.map(({ at, what, place }) => {
                const there = place == null ? undefined : map.places[place];
                return (
                  <div key={`${at}:${what}`}>
                    <dt>{at}</dt>{" "}
                    <dd>
                      <PlainText text={what} />
                      {there && !there.label ? <small> · {there.name}</small> : null}
                      {there?.pin ? (
                        <>
                          {" "}
                          <span {...markOf(there.pin)}>{there.pin.number}</span>
                        </>
                      ) : null}
                    </dd>
                  </div>
                );
              })}
            </dl>
          </li>
        ))}
      </ol>
    </div>
  );
}

function Ground({
  map: { wide, high, places, ways, scale },
  markOf,
}: {
  map: RouteMap;
  markOf: (pin: RoutePin) => object;
}) {
  // What it shows, for who cannot see it: which number is at each place.
  const says = places.map(({ name, pin }) => (pin ? `${name} ${pin.number}` : name));
  const lines = ways.map(({ shade, from, by, to }, nth) => ({
    key: `way ${nth}`,
    shade,
    d: `M${from.x} ${from.y}Q${by.x} ${by.y} ${to.x} ${to.y}`,
  }));
  return (
    <svg
      role="img"
      aria-label={[...says, scale?.says].filter(Boolean).join(", ")}
      className="plan-map"
      viewBox={`0 0 ${wide} ${high}`}
    >
      {lines.map(({ key, shade, d }) => (
        <path key={key} data-shade={shade} d={d} />
      ))}
      {places.map(({ name, at: { x, y }, pin, label }) => (
        <g key={name}>
          {pin ? (
            <g {...markOf(pin)}>
              <circle cx={x} cy={y} r={PIN} />
              <text x={x} y={y + 4}>
                {pin.number}
              </text>
            </g>
          ) : null}
          {label && !pin ? <circle cx={x} cy={y} r={DOT} /> : null}
          {label ? (
            <text x={label.at.x} y={label.at.y} textAnchor={label.anchor}>
              {name}
            </text>
          ) : null}
        </g>
      ))}
      {scale ? (
        <g className="plan-scale">
          <path
            d={`M${scale.at.x} ${scale.at.y}h${scale.wide}m0 -3v6M${scale.at.x} ${scale.at.y - 3}v6`}
          />
          <text x={scale.at.x + scale.wide / 2} y={scale.at.y - 6}>
            {scale.says}
          </text>
        </g>
      ) : null}
    </svg>
  );
}

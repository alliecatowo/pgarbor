export default function Ridge() {
  return (
    <svg className="ridge" viewBox="0 0 540 132" fill="none" aria-hidden="true">
      <defs>
        <path
          id="fir"
          d="M0 0l-5 14 2-1-6 13 4-2-8 16 6-3-10 18 13-2-1 6H4l-1-6 13 2-10-18 6 3-8-16 4 2-6-13 2 1z"
        />
        <pattern
          id="stipple"
          width="4"
          height="4"
          patternUnits="userSpaceOnUse"
        >
          <path d="M1 1h1" stroke="#275640" opacity=".24" />
        </pattern>
      </defs>
      <circle cx="353" cy="64" r="38" fill="#e3ff91" />
      <path
        d="M0 132L115 98L210 80L240 63L250 67L281 44L298 48L330 72L366 62L409 30L420 37L458 18L540 51V132"
        fill="#bad9be"
      />
      <path
        d="M100 132L249 88L316 66L342 75L386 56L466 86L540 55V132"
        fill="#8bbba1"
      />
      <path d="M212 132L381 78L416 81L466 59L540 69V132" fill="#57997b" />
      <path
        fill="url(#stipple)"
        d="M0 132L115 98L210 80L240 63L250 67L281 44L298 48L330 72L366 62L409 30L420 37L458 18L540 51V132"
      />
      {["#438269", "#23614e", "#103f35"].map((color, i) => (
        <g fill={color} key={color}>
          {Array.from({ length: 58 }, (_, j) => {
            const x = 65 + j * 8.5 + i * 44;
            const y = 145 + i * 14 - 0.17 * x + Math.sin(x / 45 + i) * 8;
            const h =
              (0.1 + Math.abs(Math.cos(j * 32 + i * 17)) ** 3 * 0.52) *
              (x / 450) ** 2 *
              (i + 1);
            return (
              <use
                key={j}
                href="#fir"
                transform={
                  "translate(" +
                  x +
                  " " +
                  Math.round(y - h * 54) +
                  ") scale(" +
                  h.toFixed(3) +
                  ")"
                }
              />
            );
          })}
          <path
            d={
              [
                "M45 132Q180 117 245 92T540 57V132",
                "M95 132Q303 90 540 77V132",
                "M140 132Q317 114 540 87V132",
              ][i]
            }
          />
        </g>
      ))}
      <path
        d="M207 35q6 0 9 4 3-5 10-6m12-10q4 0 6 3 2-4 7-4m-26 28q4 0 6 3 2-4 7-4"
        stroke="#306451"
        strokeWidth="1.6"
      />
    </svg>
  );
}

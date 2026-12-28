import http from "k6/http";

export const options = {
  discardResponseBodies: true,
  scenarios: {
    dispatch: {
      executor: "ramping-arrival-rate",
      preAllocatedVUs: 10,
      maxVUs: 1000,
      startRate: 20,
      timeUnit: "1s",
      stages: [
        { target: 10, duration: "0s" },
        { target: 100, duration: "1s" },
        { target: 1000, duration: "1s" },
        { target: 1000, duration: "1s" },
        { target: 0, duration: "0" },
      ],
      exec: "dispatch",
    },
  },
};

export function dispatch() {
  http.get(__ENV.TARGET_URL);
}

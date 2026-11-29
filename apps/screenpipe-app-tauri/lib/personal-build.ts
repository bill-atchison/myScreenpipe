// screenpipe — AI that knows everything you've seen, said, or heard
// https://screenpipe.com

// Personal build flag (PERSONAL.md), read the same way as app/providers.tsx.
// A function, not a constant, so tests can stub the variable.
export const isPersonalBuild = () =>
  /^(1|true|yes|on)$/i.test((process.env.NEXT_PUBLIC_SCREENPIPE_PERSONAL_BUILD ?? "").trim());

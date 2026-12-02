# Box clock across a Mac sleep (2026-12-02)

A hand check of Time (#587, #588), which has no guarantee row: no user seam
can make the guest clock wrong.

Setup: main at fecfb923, ad-hoc signed, a share-mode scratch box on an Apple
silicon Mac. A host loop compared `date -u` on the host with
`pinfold -- date -u` every 10 s. Each reading includes the exec's latency,
about 0.34–0.77 s, so a difference under 1 s is agreement.

| Host time | Host minus box |
|---|---|
| 17:35:21–17:41:37 | -0.52 to -0.77 s |
| lid closed about 17:41:40, opened about 17:44:15 | |
| 17:44:21, 17:44:32, 17:44:42 | +152.7 s |
| 17:44:52 onward | -0.28 to -0.39 s |

The guest clock stopped while the Mac slept, as #587 reported, and the next
time request after wake stepped it: agreement within 31 s of the first
reading after wake, inside the 70 s Time states.

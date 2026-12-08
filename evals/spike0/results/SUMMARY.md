### Per model and mode

| | pass | wall s (median) | turns (median) | tokens in+cache+out (median) | output tokens (median) | cost USD (sum) | failed scripts |
|---|---|---|---|---|---|---|---|
| anthropic/claude-haiku-5-5:low std | 24/24 | 7.8 | 4 | 18205 | 1134 | 0.0344 | 0 |
| anthropic/claude-haiku-5-5:low code | 23/24 | 9.1 | 4 | 21717 | 1113 | 0.0382 | 14 |
| anthropic/claude-sonnet-5-5:low std | 24/24 | 7.2 | 4 | 18074 | 602 | 0.3915 | 0 |
| anthropic/claude-sonnet-5-5:low code | 24/24 | 6.8 | 3 | 15814 | 604 | 0.4061 | 9 |
| anthropic/claude-haiku-5-5:low code0 | 0/2 | 12.8 | 7.5 | 17094 | 1436 | 0.0025 | 3 |

### Per task

| | pass | wall s (median) | turns (median) | tokens in+cache+out (median) | output tokens (median) | cost USD (sum) | failed scripts |
|---|---|---|---|---|---|---|---|
| T1 haiku-5-5:low code | 3/3 | 10.1 | 6 | 32715 | 1036 | 0.0044 | 3 |
| T1 haiku-5-5:low code0 | 0/1 | 12.2 | 7 | 15837 | 1559 | 0.0014 | 1 |
| T1 haiku-5-5:low std | 3/3 | 11.3 | 5 | 26378 | 1406 | 0.0044 | 0 |
| T1 sonnet-5-5:low code | 3/3 | 6.2 | 4 | 20549 | 431 | 0.0443 | 0 |
| T1 sonnet-5-5:low std | 3/3 | 6.0 | 4 | 18727 | 413 | 0.0404 | 0 |
| T2 haiku-5-5:low code | 3/3 | 5.9 | 3 | 14826 | 682 | 0.0024 | 0 |
| T2 haiku-5-5:low std | 3/3 | 5.6 | 3 | 13587 | 591 | 0.0023 | 0 |
| T2 sonnet-5-5:low code | 3/3 | 4.9 | 3 | 14677 | 380 | 0.0275 | 0 |
| T2 sonnet-5-5:low std | 3/3 | 5.6 | 3 | 13092 | 414 | 0.0270 | 0 |
| T3 haiku-5-5:low code | 3/3 | 9.6 | 4 | 24870 | 1298 | 0.0049 | 0 |
| T3 haiku-5-5:low code0 | 0/1 | 13.3 | 8 | 18351 | 1313 | 0.0011 | 2 |
| T3 haiku-5-5:low std | 3/3 | 13.7 | 5 | 29702 | 2309 | 0.0059 | 0 |
| T3 sonnet-5-5:low code | 3/3 | 7.0 | 3 | 15213 | 725 | 0.0462 | 0 |
| T3 sonnet-5-5:low std | 3/3 | 7.6 | 4 | 16469 | 616 | 0.0400 | 0 |
| T4 haiku-5-5:low code | 3/3 | 8.3 | 4 | 21408 | 1130 | 0.0037 | 0 |
| T4 haiku-5-5:low std | 3/3 | 7.9 | 3 | 15909 | 1140 | 0.0038 | 0 |
| T4 sonnet-5-5:low code | 3/3 | 6.9 | 3 | 15766 | 830 | 0.0502 | 0 |
| T4 sonnet-5-5:low std | 3/3 | 12.9 | 4 | 22523 | 1403 | 0.0675 | 0 |
| T5 haiku-5-5:low code | 3/3 | 7.5 | 4 | 20279 | 800 | 0.0023 | 0 |
| T5 haiku-5-5:low std | 3/3 | 7.4 | 4 | 19342 | 800 | 0.0024 | 0 |
| T5 sonnet-5-5:low code | 3/3 | 7.8 | 4 | 15862 | 565 | 0.0356 | 0 |
| T5 sonnet-5-5:low std | 3/3 | 6.9 | 3 | 13034 | 603 | 0.0331 | 0 |
| T6 haiku-5-5:low code | 3/3 | 9.9 | 4 | 27917 | 1615 | 0.0069 | 0 |
| T6 haiku-5-5:low std | 3/3 | 13.5 | 5 | 35199 | 1940 | 0.0073 | 0 |
| T6 sonnet-5-5:low code | 3/3 | 7.4 | 4 | 23213 | 650 | 0.0593 | 0 |
| T6 sonnet-5-5:low std | 3/3 | 7.7 | 4 | 20985 | 610 | 0.0541 | 0 |
| T7 haiku-5-5:low code | 2/3 | 19.8 | 8 | 56262 | 3797 | 0.0109 | 11 |
| T7 haiku-5-5:low std | 3/3 | 11.7 | 5 | 25121 | 1577 | 0.0056 | 0 |
| T7 sonnet-5-5:low code | 3/3 | 19.3 | 8 | 44219 | 2640 | 0.1088 | 9 |
| T7 sonnet-5-5:low std | 3/3 | 18.4 | 6 | 32026 | 2007 | 0.0993 | 0 |
| T8 haiku-5-5:low code | 3/3 | 5.6 | 3 | 15000 | 775 | 0.0027 | 0 |
| T8 haiku-5-5:low std | 3/3 | 7.2 | 3 | 13644 | 978 | 0.0026 | 0 |
| T8 sonnet-5-5:low code | 3/3 | 5.9 | 3 | 14371 | 494 | 0.0342 | 0 |
| T8 sonnet-5-5:low std | 3/3 | 6.7 | 3 | 13489 | 539 | 0.0301 | 0 |

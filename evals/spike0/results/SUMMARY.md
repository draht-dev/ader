### Per model and mode

| | pass | wall s (median) | turns (median) | tokens in+cache+out (median) | output tokens (median) | cost USD (sum) | failed scripts |
|---|---|---|---|---|---|---|---|
| anthropic/claude-haiku-5-5:low std | 31/33 | 11.7 | 5 | 25695 | 1561 | 0.0953 | 0 |
| anthropic/claude-haiku-5-5:low code | 30/33 | 9.9 | 4 | 27292 | 1262 | 0.0817 | 43 |
| anthropic/claude-sonnet-5-5:low std | 33/33 | 7.9 | 4 | 19093 | 645 | 0.9594 | 0 |
| anthropic/claude-sonnet-5-5:low code | 33/33 | 7.2 | 4 | 19835 | 725 | 0.9053 | 31 |
| anthropic/claude-haiku-5-5:low code0 | 0/2 | 12.8 | 7.5 | 17094 | 1436 | 0.0025 | 3 |
| anthropic/claude-haiku-5-5:low codeh | 32/33 | 10.4 | 4 | 25422 | 1321 | 0.0651 | 6 |
| anthropic/claude-sonnet-5-5:low codeh | 13/15 | 8.7 | 3 | 17727 | 950 | 0.3246 | 0 |

### Per task

| | pass | wall s (median) | turns (median) | tokens in+cache+out (median) | output tokens (median) | cost USD (sum) | failed scripts |
|---|---|---|---|---|---|---|---|
| T1 haiku-5-5:low code | 3/3 | 10.1 | 6 | 32715 | 1036 | 0.0044 | 3 |
| T1 haiku-5-5:low code0 | 0/1 | 12.2 | 7 | 15837 | 1559 | 0.0014 | 1 |
| T1 haiku-5-5:low codeh | 3/3 | 9.5 | 5 | 31097 | 1098 | 0.0045 | 0 |
| T1 haiku-5-5:low std | 3/3 | 11.3 | 5 | 26378 | 1406 | 0.0044 | 0 |
| T1 sonnet-5-5:low code | 3/3 | 6.2 | 4 | 20549 | 431 | 0.0443 | 0 |
| T1 sonnet-5-5:low codeh | 3/3 | 6.1 | 4 | 21470 | 423 | 0.0429 | 0 |
| T1 sonnet-5-5:low std | 3/3 | 6.0 | 4 | 18727 | 413 | 0.0404 | 0 |
| T10 haiku-5-5:low code | 2/3 | 21.8 | 8 | 69127 | 4247 | 0.0118 | 11 |
| T10 haiku-5-5:low codeh | 3/3 | 11.4 | 4 | 27649 | 1952 | 0.0056 | 0 |
| T10 haiku-5-5:low std | 2/3 | 26.1 | 10 | 86894 | 5408 | 0.0150 | 0 |
| T10 sonnet-5-5:low code | 3/3 | 17.2 | 6 | 31939 | 2421 | 0.1048 | 7 |
| T10 sonnet-5-5:low codeh | 3/3 | 8.5 | 3 | 16288 | 872 | 0.0498 | 0 |
| T10 sonnet-5-5:low std | 3/3 | 29.1 | 8 | 47125 | 3117 | 0.1428 | 0 |
| T11 haiku-5-5:low code | 2/3 | 20.3 | 6 | 69139 | 3831 | 0.0132 | 5 |
| T11 haiku-5-5:low codeh | 3/3 | 13.7 | 4 | 43937 | 2925 | 0.0121 | 1 |
| T11 haiku-5-5:low std | 2/3 | 28.4 | 8 | 114741 | 6869 | 0.0221 | 0 |
| T11 sonnet-5-5:low code | 3/3 | 21.2 | 6 | 72208 | 2876 | 0.2082 | 7 |
| T11 sonnet-5-5:low codeh | 3/3 | 14.8 | 3 | 26516 | 2003 | 0.1322 | 0 |
| T11 sonnet-5-5:low std | 3/3 | 23.6 | 7 | 72108 | 2409 | 0.2135 | 0 |
| T2 haiku-5-5:low code | 3/3 | 5.9 | 3 | 14826 | 682 | 0.0024 | 0 |
| T2 haiku-5-5:low codeh | 3/3 | 6.8 | 3 | 15606 | 1165 | 0.0035 | 0 |
| T2 haiku-5-5:low std | 3/3 | 5.6 | 3 | 13587 | 591 | 0.0023 | 0 |
| T2 sonnet-5-5:low code | 3/3 | 4.9 | 3 | 14677 | 380 | 0.0275 | 0 |
| T2 sonnet-5-5:low std | 3/3 | 5.6 | 3 | 13092 | 414 | 0.0270 | 0 |
| T3 haiku-5-5:low code | 3/3 | 9.6 | 4 | 24870 | 1298 | 0.0049 | 0 |
| T3 haiku-5-5:low code0 | 0/1 | 13.3 | 8 | 18351 | 1313 | 0.0011 | 2 |
| T3 haiku-5-5:low codeh | 3/3 | 11.4 | 4 | 24632 | 1696 | 0.0056 | 0 |
| T3 haiku-5-5:low std | 3/3 | 13.7 | 5 | 29702 | 2309 | 0.0059 | 0 |
| T3 sonnet-5-5:low code | 3/3 | 7.0 | 3 | 15213 | 725 | 0.0462 | 0 |
| T3 sonnet-5-5:low std | 3/3 | 7.6 | 4 | 16469 | 616 | 0.0400 | 0 |
| T4 haiku-5-5:low code | 3/3 | 8.3 | 4 | 21408 | 1130 | 0.0037 | 0 |
| T4 haiku-5-5:low codeh | 3/3 | 6.3 | 3 | 16830 | 1093 | 0.0037 | 0 |
| T4 haiku-5-5:low std | 3/3 | 7.9 | 3 | 15909 | 1140 | 0.0038 | 0 |
| T4 sonnet-5-5:low code | 3/3 | 6.9 | 3 | 15766 | 830 | 0.0502 | 0 |
| T4 sonnet-5-5:low std | 3/3 | 12.9 | 4 | 22523 | 1403 | 0.0675 | 0 |
| T5 haiku-5-5:low code | 3/3 | 7.5 | 4 | 20279 | 800 | 0.0023 | 0 |
| T5 haiku-5-5:low codeh | 3/3 | 6.3 | 4 | 16949 | 574 | 0.0022 | 0 |
| T5 haiku-5-5:low std | 3/3 | 7.4 | 4 | 19342 | 800 | 0.0024 | 0 |
| T5 sonnet-5-5:low code | 3/3 | 7.8 | 4 | 15862 | 565 | 0.0356 | 0 |
| T5 sonnet-5-5:low std | 3/3 | 6.9 | 3 | 13034 | 603 | 0.0331 | 0 |
| T6 haiku-5-5:low code | 3/3 | 9.9 | 4 | 27917 | 1615 | 0.0069 | 0 |
| T6 haiku-5-5:low codeh | 3/3 | 10.6 | 5 | 29529 | 1487 | 0.0057 | 2 |
| T6 haiku-5-5:low std | 3/3 | 13.5 | 5 | 35199 | 1940 | 0.0073 | 0 |
| T6 sonnet-5-5:low code | 3/3 | 7.4 | 4 | 23213 | 650 | 0.0593 | 0 |
| T6 sonnet-5-5:low std | 3/3 | 7.7 | 4 | 20985 | 610 | 0.0541 | 0 |
| T7 haiku-5-5:low code | 2/3 | 19.8 | 8 | 56262 | 3797 | 0.0109 | 11 |
| T7 haiku-5-5:low codeh | 2/3 | 18.6 | 6 | 39430 | 2905 | 0.0108 | 1 |
| T7 haiku-5-5:low std | 3/3 | 11.7 | 5 | 25121 | 1577 | 0.0056 | 0 |
| T7 sonnet-5-5:low code | 3/3 | 19.3 | 8 | 44219 | 2640 | 0.1088 | 9 |
| T7 sonnet-5-5:low codeh | 1/3 | 5.9 | 2 | 10226 | 642 | 0.0447 | 0 |
| T7 sonnet-5-5:low std | 3/3 | 18.4 | 6 | 32026 | 2007 | 0.0993 | 0 |
| T8 haiku-5-5:low code | 3/3 | 5.6 | 3 | 15000 | 775 | 0.0027 | 0 |
| T8 haiku-5-5:low codeh | 3/3 | 6.7 | 3 | 15667 | 966 | 0.0030 | 0 |
| T8 haiku-5-5:low std | 3/3 | 7.2 | 3 | 13644 | 978 | 0.0026 | 0 |
| T8 sonnet-5-5:low code | 3/3 | 5.9 | 3 | 14371 | 494 | 0.0342 | 0 |
| T8 sonnet-5-5:low std | 3/3 | 6.7 | 3 | 13489 | 539 | 0.0301 | 0 |
| T9 haiku-5-5:low code | 3/3 | 37.0 | 10 | 96497 | 7454 | 0.0185 | 13 |
| T9 haiku-5-5:low codeh | 3/3 | 19.8 | 5 | 30586 | 3038 | 0.0084 | 2 |
| T9 haiku-5-5:low std | 3/3 | 46.6 | 18 | 205548 | 9644 | 0.0238 | 0 |
| T9 sonnet-5-5:low code | 3/3 | 27.4 | 8 | 55061 | 4188 | 0.1862 | 8 |
| T9 sonnet-5-5:low codeh | 3/3 | 10.4 | 3 | 16095 | 978 | 0.0550 | 0 |
| T9 sonnet-5-5:low std | 3/3 | 38.1 | 10 | 69435 | 4308 | 0.2116 | 0 |

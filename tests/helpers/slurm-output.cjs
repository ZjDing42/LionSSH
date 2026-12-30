'use strict';

// Job name is last so it can contain spaces and pipes.
const queueCommand = "squeue -o '%Q|%i|%P|%u|%t|%M|%D|%R|%j'";
const gpuQueueCommand = 'squeue --local --json -t RUNNING,COMPLETING,SUSPENDED,CONFIGURING';
const mineQueueCommand = `${queueCommand} -u tester`;
const runningJobName = 'train_model_blackwell | validation';
const mineQueue = `PRIORITY|JOBID|PARTITION|USER|ST|TIME|NODES|NODELIST(REASON)|NAME\n3427|4201|gpu|tester|R|1:02:03|2|gpu[01-02]|${runningJobName}\n0|4202|gpu|tester|PD|0:00|1|(Resources)|next\n`;
const allQueue = `${mineQueue}98765|4203|batch|another|CG|2-01:02:03|1|cpu09|other\n`;

const runningQueueCommand = "squeue -h -u tester -t R -o '%i|%j|%D|%N'";
const runningQueue = '4201|train|2|gpu[01-02]\n';
module.exports = { runningQueueCommand, runningQueue, mineQueue, allQueue, queueCommand, gpuQueueCommand, mineQueueCommand, runningJobName };

# Turn a repeated task into a workflow

With an agent profile for the `builder` role, open **Workflows → New workflow**. Describe a task or choose **Build from a run** to reuse the steps and choices from a finished run. Review what the builder sees and choose **Start guided run**.

You can also start from the terminal.

```sh
yunta run yunta/workflow-builder "When I add a command, check that it has a usage example and report what's missing."
```

Answer the questions in the run. You can describe the work in your own words. The builder reads the project and writes a draft in the run. It leaves your files alone.

Review the map, steps and YAML. Check what each step can change. Choose **Request changes** with a note such as “Include the file and line for each example.” The builder revises the draft using your answers.

Choose **Accept the draft** when it matches your routine. Give the workflow a name and choose **Approve & save**, or choose **Accept only** to save later from the finished run. Saving checks the accepted YAML without running it.

Inspect `workflow_outputs.workflow` in `yunta receipt <run-id> --json`. To save the accepted draft in the project, use `yunta new <name> --from-run <run-id>`. Replace `<name>` with a name such as `check-examples` and `<run-id>` with the builder run ID. Check the saved workflow with `yunta check <name>` before you run it.

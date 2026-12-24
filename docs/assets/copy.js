// A copy button on every .code block.
document.querySelectorAll(".code").forEach(function (box) {
  if (!navigator.clipboard) return;
  var button = document.createElement("button");
  button.type = "button";
  button.className = "copy";
  button.textContent = "Copy";
  button.setAttribute("aria-live", "polite");
  button.addEventListener("click", function () {
    var text = box.querySelector("pre").textContent.trim() + "\n";
    navigator.clipboard.writeText(text).then(
      function () { button.textContent = "Copied"; },
      function () { button.textContent = "Select and copy"; }
    ).then(function () {
      setTimeout(function () { button.textContent = "Copy"; }, 2000);
    });
  });
  box.appendChild(button);
});

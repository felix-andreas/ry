# A model frame has its class before its row names.
names(attributes(lm(sr ~ pop15, LifeCycleSavings)$model))
